//! Queries: what each output column of a query is computed from, row group by row group.

use std::collections::BTreeSet;
use std::rc::Rc;

use kumosql_sql::ast::*;

use crate::catalog::LineageError;
use crate::expr::{struct_of, AggCtx, Env, Tri, AGGREGATES};
use crate::interp::{Interp, Stop, R};
use crate::model::{Dom, Node, Nodes, Origin, Shape, Val};
use crate::rel::{sig_of, ARow, OpenSrc, Range, RelCol, Relation, Schema};
use crate::state::{Slot, State, TableObj};

/// One evaluated `SELECT` item.
struct Item {
    name: String,
    val: Val,
}

impl Interp {
    /// Evaluate a query to a relation.
    pub(crate) fn eval_query(&self, q: &Query, env: &Env, st: &State) -> R<Relation> {
        self.tick()?;
        let mut env2 = env.clone();
        if let Some(with) = &q.with {
            for cte in &with.ctes {
                let name = cte.name.value.to_lowercase();
                let rel = if with.recursive && reads_name(&cte.query, &name) {
                    self.eval_recursive_cte(&name, &cte.query, &env2, st)?
                } else {
                    self.eval_query(&cte.query, &env2, st)?
                };
                env2.ctes.push((name, Rc::new(rel)));
            }
        }
        let limit_zero = q
            .limit
            .as_ref()
            .is_some_and(|l| matches!(&l.count, Expr::Literal(Literal::Int(n)) if n.trim() == "0"));
        let order: &[OrderByExpr] = if q.limit.is_some() { &q.order_by } else { &[] };
        let mut rel = match &q.body {
            SetExpr::Select(s) => self.eval_select(s, &env2, st, order)?,
            other => {
                let mut rel = self.eval_set_expr(other, &env2, st)?;
                if !order.is_empty() {
                    self.order_conditions(&mut rel, order, &env2, st)?;
                }
                rel
            }
        };
        if limit_zero {
            rel.rows.clear();
        }
        let mut pending_order: Vec<OrderByExpr> = Vec::new();
        for pipe in &q.pipes {
            rel = self.eval_pipe(pipe, rel, &env2, st, &mut pending_order)?;
        }
        Ok(rel)
    }

    fn eval_set_expr(&self, body: &SetExpr, env: &Env, st: &State) -> R<Relation> {
        match body {
            SetExpr::Select(s) => self.eval_select(s, env, st, &[]),
            SetExpr::Query(q) => self.eval_query(q, env, st),
            SetExpr::From(items) => self.eval_from(items, env, st),
            SetExpr::SetOperation {
                op,
                mode,
                corresponding,
                left,
                right,
                ..
            } => {
                let l = self.eval_set_expr(left, env, st)?;
                let r = self.eval_set_expr(right, env, st)?;
                self.set_operation(*op, *mode, corresponding.as_ref(), l, vec![r])
            }
        }
    }

    fn set_operation(
        &self,
        op: SetOperator,
        mode: Option<SetOpMode>,
        corresponding: Option<&Corresponding>,
        left: Relation,
        rights: Vec<Relation>,
    ) -> R<Relation> {
        let by_name = corresponding.is_some();
        let mut names: Vec<String> = left.schema.names();
        if by_name {
            if (matches!(mode, Some(SetOpMode::Full) | Some(SetOpMode::Left)) || mode.is_none())
                && matches!(mode, Some(SetOpMode::Full))
            {
                for r in &rights {
                    for n in r.schema.names() {
                        if !names.iter().any(|x| x.eq_ignore_ascii_case(&n)) {
                            names.push(n);
                        }
                    }
                }
            }
            // a plain CORRESPONDING keeps the columns every branch has (INNER)
            let plain_corresponding = mode.is_none()
                && matches!(
                    corresponding,
                    Some(Corresponding::Corresponding { strict: false, .. })
                );
            if matches!(mode, Some(SetOpMode::Inner)) || plain_corresponding {
                names.retain(|n| {
                    rights
                        .iter()
                        .all(|r| r.schema.names().iter().any(|x| x.eq_ignore_ascii_case(n)))
                });
            }
            if let Some(Corresponding::ByName(on)) = corresponding {
                if !on.is_empty() {
                    names = on.iter().map(|i| i.value.clone()).collect();
                }
            }
            if let Some(Corresponding::Corresponding { by, .. }) = corresponding {
                if !by.is_empty() {
                    names = by.iter().map(|i| i.value.clone()).collect();
                }
            }
        }
        let align = |rel: &Relation| -> Vec<ARow> {
            if !by_name {
                return rel
                    .rows
                    .iter()
                    .map(|r| {
                        let mut r = r.clone();
                        r.vals.truncate(names.len());
                        while r.vals.len() < names.len() {
                            r.vals.push(Val::empty_null());
                        }
                        r
                    })
                    .collect();
            }
            let own = rel.schema.names();
            rel.rows
                .iter()
                .map(|r| {
                    let vals = names
                        .iter()
                        .map(|n| {
                            own.iter()
                                .position(|x| x.eq_ignore_ascii_case(n))
                                .map(|k| r.vals[k].clone())
                                .unwrap_or_else(Val::empty_null)
                        })
                        .collect();
                    ARow {
                        vals,
                        opens: Vec::new(),
                        rows: r.rows.clone(),
                        sig: r.sig,
                    }
                })
                .collect()
        };
        let mut rows: Vec<ARow> = align(&left)
            .into_iter()
            .map(|mut r| {
                r.sig = sig_of(("L", r.sig));
                r.opens.clear();
                r
            })
            .collect();
        match op {
            SetOperator::Union => {
                for (k, r) in rights.iter().enumerate() {
                    for mut row in align(r) {
                        row.sig = sig_of(("R", k, row.sig));
                        row.opens.clear();
                        rows.push(row);
                    }
                }
            }
            SetOperator::Intersect | SetOperator::Except => {
                let mut cond = Nodes::new();
                let mut any = false;
                for r in &rights {
                    for row in align(r) {
                        any = true;
                        for v in &row.vals {
                            cond.extend(v.all());
                        }
                        cond.extend(row.rows.all());
                    }
                }
                if op == SetOperator::Intersect && !any {
                    rows.clear();
                }
                for row in rows.iter_mut() {
                    row.add_cond(&cond);
                }
            }
        }
        Ok(Relation::named(&names, rows))
    }

    fn eval_recursive_cte(&self, name: &str, q: &Query, env: &Env, st: &State) -> R<Relation> {
        // a recursive CTE is `base UNION ALL step`; iterate the step until nothing changes
        let (base, step) = match &q.body {
            SetExpr::SetOperation {
                op: SetOperator::Union,
                left,
                right,
                ..
            } => (left.as_ref(), right.as_ref()),
            _ => return self.eval_query(q, env, st),
        };
        let mut acc = self.eval_set_expr(base, env, st)?;
        for r in acc.rows.iter_mut() {
            r.sig = sig_of(("base", r.sig));
        }
        let names = acc.schema.names();
        for _ in 0..1000 {
            let mut env2 = env.clone();
            env2.ctes.push((name.to_string(), Rc::new(acc.clone())));
            let step_rel = self.eval_set_expr(step, &env2, st)?;
            let mut next = acc.clone();
            for mut row in step_rel.rows {
                row.vals.truncate(names.len());
                row.sig = sig_of(("step", row.sig));
                // a row from the step has the same identity whatever iteration made it
                next.rows.push(row);
            }
            next.dedupe();
            if next.rows == acc.rows {
                return Ok(acc);
            }
            acc = next;
        }
        Ok(acc)
    }

    /// `ORDER BY` with `LIMIT`: the order keys decide which rows remain.
    fn order_conditions(
        &self,
        rel: &mut Relation,
        order: &[OrderByExpr],
        env: &Env,
        st: &State,
    ) -> R<()> {
        let schema = rel.schema.clone();
        for row in rel.rows.iter_mut() {
            let env2 = env.with_frame(schema.clone(), row.clone());
            let mut cond = Nodes::new();
            for o in order {
                let v = match ordinal(&o.expr) {
                    Some(k) if k >= 1 && k <= row.vals.len() => row.vals[k - 1].clone(),
                    _ => self.eval(&o.expr, &env2, st)?,
                };
                cond.extend(v.all());
            }
            row.add_cond(&cond);
        }
        Ok(())
    }

    // ------------------------------------------------------------------ SELECT

    pub(crate) fn eval_select(
        &self,
        s: &Select,
        env: &Env,
        st: &State,
        order: &[OrderByExpr],
    ) -> R<Relation> {
        if !s.window.is_empty() {
            self.windows.borrow_mut().extend(s.window.iter().cloned());
        }
        let from = if s.from.is_empty() {
            Relation::new(
                Schema::default(),
                vec![ARow {
                    vals: Vec::new(),
                    opens: Vec::new(),
                    rows: Val::origin(Origin::constant("ROW")),
                    sig: 0,
                }],
            )
        } else {
            self.eval_from(&s.from, env, st)?
        };
        let from = self.filter(from, s.where_clause.as_ref(), env, st)?;
        let aggregated = s.group_by.is_some()
            || s.projection.iter().any(|i| match i {
                SelectItem::Expr { expr, .. } => has_aggregate(expr),
                _ => false,
            })
            || s.having.as_ref().is_some_and(has_aggregate);
        let schema = from.schema.clone();
        let mut out_rows: Vec<ARow> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        let group_exprs = self.group_exprs(s);
        if aggregated && group_exprs.is_none() {
            // one row over every input row (or over none)
            let mut acc: Option<(Vec<Item>, Val)> = None;
            if from.rows.is_empty() {
                let mut env2 = env.with_frame(
                    schema.clone(),
                    ARow {
                        vals: schema.cols.iter().map(|_| Val::empty_null()).collect(),
                        opens: schema.open.iter().map(|_| Val::default()).collect(),
                        rows: Val::default(),
                        sig: 0,
                    },
                );
                env2.agg = Some(Rc::new(AggCtx {
                    keys: Nodes::new(),
                    empty: true,
                }));
                let items = self.eval_items(s, &env2, st)?;
                acc = Some((items, Val::default()));
            }
            for row in &from.rows {
                let mut env2 = env.with_frame(schema.clone(), row.clone());
                env2.agg = Some(Rc::new(AggCtx::default()));
                let items = self.eval_items(s, &env2, st)?;
                acc = Some(match acc {
                    None => (items, row.rows.clone()),
                    Some((prev, rows)) => {
                        let merged = prev
                            .into_iter()
                            .zip(items)
                            .map(|(a, b)| Item {
                                name: a.name,
                                val: a.val.join(&b.val),
                            })
                            .collect();
                        (merged, rows.join(&row.rows))
                    }
                });
            }
            let (items, mut rows) = acc.unwrap();
            // an aggregate without GROUP BY returns its one row whatever its input
            rows.d = Nodes::from([crate::model::Node::Origin(Origin::constant("ROW"))]);
            names = items.iter().map(|i| i.name.clone()).collect();
            let sig = sig_of(("agg", from.rows.iter().map(|r| r.sig).collect::<Vec<_>>()));
            let mut row = ARow {
                vals: items.into_iter().map(|i| i.val).collect(),
                opens: Vec::new(),
                rows,
                sig,
            };
            if let Some(h) = &s.having {
                let mut env2 = env.with_frame(schema.clone(), row.clone());
                env2.agg = Some(Rc::new(AggCtx::default()));
                if let Some(first) = from.rows.first() {
                    env2.frames.last_mut().unwrap().row = first.clone();
                }
                let (v, t) = self.truth(h, &env2, st)?;
                if t != Tri::False {
                    row.add_cond(&v.all());
                    out_rows.push(row);
                }
            } else {
                out_rows.push(row);
            }
        } else {
            // rows split on the conditions their values choose between
            let atoms = if !aggregated && s.qualify.is_none() && order.is_empty() {
                split_atoms(s)
            } else {
                Vec::new()
            };
            let mut variants: Vec<(Env, ARow)> = Vec::new();
            for row in &from.rows {
                let base = env.with_frame(schema.clone(), row.clone());
                let split = self.split_row(base, &atoms, st)?;
                let many = split.len() > 1;
                for (k, e) in split.into_iter().enumerate() {
                    let mut r = e.frames.last().expect("frame").row.clone();
                    if many {
                        r.sig = sig_of((row.sig, "variant", k));
                    }
                    variants.push((e, r));
                }
            }
            for (env2, row) in &variants {
                let mut env2 = env2.clone();
                let mut row_out = row.clone();
                if aggregated {
                    let mut keys = Nodes::new();
                    for g in group_exprs.as_deref().unwrap_or(&[]) {
                        let v = self.eval(g, &env2, st)?;
                        keys.extend(v.all());
                    }
                    env2.agg = Some(Rc::new(AggCtx { keys, empty: false }));
                }
                let items = self.eval_items(s, &env2, st)?;
                if names.is_empty() {
                    names = items.iter().map(|i| i.name.clone()).collect();
                }
                row_out.vals = items.into_iter().map(|i| i.val).collect();
                row_out.opens.clear();
                if let Some(h) = &s.having {
                    let (v, t) = self.truth(h, &env2, st)?;
                    if t == Tri::False {
                        continue;
                    }
                    row_out.add_cond(&v.all());
                }
                out_rows.push(row_out);
            }
            if names.is_empty() {
                names = self.item_names(s, &schema)?;
            }
        }
        // QUALIFY and ORDER BY ... LIMIT see the output aliases
        let out_schema = Rc::new(Schema {
            cols: names.iter().map(|n| RelCol::new(n, &[])).collect(),
            ..Schema::default()
        });
        if s.qualify.is_some() || !order.is_empty() {
            let mut kept = Vec::new();
            for (k, row) in out_rows.into_iter().enumerate() {
                let input = from.rows.get(k).cloned().unwrap_or_else(|| ARow {
                    vals: schema.cols.iter().map(|_| Val::default()).collect(),
                    opens: schema.open.iter().map(|_| Val::default()).collect(),
                    rows: row.rows.clone(),
                    sig: row.sig,
                });
                let mut env2 = env.with_frame(schema.clone(), input);
                env2.frames.push(crate::expr::Frame {
                    schema: out_schema.clone(),
                    row: row.clone(),
                });
                let mut row = row;
                if let Some(qf) = &s.qualify {
                    let (v, t) = self.truth(qf, &env2, st)?;
                    if t == Tri::False {
                        continue;
                    }
                    row.add_cond(&v.all());
                }
                let mut cond = Nodes::new();
                for o in order {
                    let v = match ordinal(&o.expr) {
                        Some(k) if k >= 1 && k <= row.vals.len() => row.vals[k - 1].clone(),
                        _ => self.eval(&o.expr, &env2, st)?,
                    };
                    cond.extend(v.all());
                }
                row.add_cond(&cond);
                kept.push(row);
            }
            out_rows = kept;
        }
        let rel = match s.select_as {
            Some(SelectAs::Struct) => {
                let rows = out_rows
                    .into_iter()
                    .map(|r| ARow {
                        vals: vec![struct_of(&names, &r.vals)],
                        opens: Vec::new(),
                        rows: r.rows,
                        sig: r.sig,
                    })
                    .collect();
                Relation::named(&[String::new()], rows)
            }
            _ => Relation::named(&names, out_rows),
        };
        Ok(rel)
    }

    /// The `GROUP BY` expressions (ordinals and aliases replaced), or `None` without one.
    fn group_exprs(&self, s: &Select) -> Option<Vec<Expr>> {
        let gb = s.group_by.as_ref()?;
        let item_expr = |k: usize| -> Option<Expr> {
            match s.projection.get(k)? {
                SelectItem::Expr { expr, .. } => Some(expr.clone()),
                _ => None,
            }
        };
        let resolve = |e: &Expr| -> Expr {
            if let Some(k) = ordinal(e) {
                if let Some(x) = item_expr(k.saturating_sub(1)) {
                    return x;
                }
            }
            if let Expr::Identifier(id) = e {
                for item in &s.projection {
                    if let SelectItem::Expr {
                        expr,
                        alias: Some(a),
                    } = item
                    {
                        if a.value.eq_ignore_ascii_case(&id.value)
                            && !is_plain_column(expr, &id.value)
                        {
                            return expr.clone();
                        }
                    }
                }
            }
            e.clone()
        };
        let mut out = Vec::new();
        fn flatten(item: &GroupByItem, out: &mut Vec<Expr>) {
            match item {
                GroupByItem::Expr(e) => out.push(e.clone()),
                GroupByItem::Rollup(es) | GroupByItem::Cube(es) => out.extend(es.iter().cloned()),
                GroupByItem::GroupingSets(items) => items.iter().for_each(|i| flatten(i, out)),
                GroupByItem::Empty => {}
            }
        }
        match gb {
            GroupBy::All => {
                for item in &s.projection {
                    if let SelectItem::Expr { expr, .. } = item {
                        if !has_aggregate(expr) {
                            out.push(expr.clone());
                        }
                    }
                }
            }
            GroupBy::Items(items) => {
                let mut raw = Vec::new();
                items.iter().for_each(|i| flatten(i, &mut raw));
                out = raw.iter().map(resolve).collect();
                if items.iter().all(|i| matches!(i, GroupByItem::Empty)) {
                    return None;
                }
            }
        }
        Some(out)
    }

    fn item_names(&self, s: &Select, schema: &Schema) -> R<Vec<String>> {
        let mut names = Vec::new();
        for (k, item) in s.projection.iter().enumerate() {
            match item {
                SelectItem::Expr { expr, alias } => names.push(
                    alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| expr.implicit_name())
                        .unwrap_or_else(|| format!("_f{k}")),
                ),
                SelectItem::Wildcard(opts) => {
                    for (_, n) in self.star_columns(schema, None, opts)? {
                        names.push(n);
                    }
                }
                SelectItem::QualifiedWildcard { .. } => {
                    // with no rows the names do not matter: nothing is written
                }
            }
        }
        Ok(names)
    }

    /// The columns `*` (or `t.*`) expands to: (column index, name).
    fn star_columns(
        &self,
        schema: &Schema,
        range: Option<&Range>,
        opts: &WildcardOptions,
    ) -> R<Vec<(usize, String)>> {
        if let Some(o) = range.and_then(|r| r.open).or_else(|| {
            if range.is_none() && !schema.open.is_empty() {
                Some(0)
            } else {
                None
            }
        }) {
            let src = &schema.open[o];
            return Err(Stop::Input(LineageError::MissingTableSchema {
                table: src.table.clone().unwrap_or_else(|| src.label.clone()),
                needed_for: "to expand *".to_string(),
                statement: self.where_(),
            }));
        }
        let mut out = Vec::new();
        let candidates: Vec<usize> = match range {
            Some(r) => r.cols.clone(),
            None => {
                let mut v: Vec<usize> = schema.using.iter().map(|(_, k)| *k).collect();
                v.extend(
                    schema
                        .cols
                        .iter()
                        .enumerate()
                        .filter(|(k, c)| !c.hidden && !schema.using.iter().any(|(_, u)| u == k))
                        .map(|(k, _)| k),
                );
                v
            }
        };
        for k in candidates {
            let c = &schema.cols[k];
            if c.hidden && range.is_some() {
                continue;
            }
            if opts
                .except
                .iter()
                .any(|e| e.value.eq_ignore_ascii_case(&c.name))
            {
                continue;
            }
            out.push((k, c.name.clone()));
        }
        Ok(out)
    }

    fn eval_items(&self, s: &Select, env: &Env, st: &State) -> R<Vec<Item>> {
        let frame = env.frames.last().cloned();
        let mut items = Vec::new();
        for (k, item) in s.projection.iter().enumerate() {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let val = self.eval(expr, env, st)?;
                    let name = alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| expr.implicit_name())
                        .unwrap_or_else(|| format!("_f{k}"));
                    items.push(Item { name, val });
                }
                SelectItem::Wildcard(opts) => {
                    let f = frame
                        .as_ref()
                        .ok_or_else(|| self.fail("SELECT * without FROM"))?;
                    for (col, name) in self.star_columns(&f.schema, None, opts)? {
                        let val = self.replaced(&name, &f.row.vals[col], opts, env, st)?;
                        items.push(Item { name, val });
                    }
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    let f = frame
                        .as_ref()
                        .ok_or_else(|| self.fail("t.* without FROM"))?;
                    let range = match qualifier {
                        Expr::Identifier(id) => f.schema.range(&id.value).cloned(),
                        _ => None,
                    };
                    match range {
                        Some(r) if r.value.is_none() => {
                            for (col, name) in self.star_columns(&f.schema, Some(&r), options)? {
                                let val =
                                    self.replaced(&name, &f.row.vals[col], options, env, st)?;
                                items.push(Item { name, val });
                            }
                        }
                        _ => {
                            // a struct: its fields
                            let v = self.eval(qualifier, env, st)?;
                            for name in self.struct_field_names(&v)? {
                                if options
                                    .except
                                    .iter()
                                    .any(|e| e.value.eq_ignore_ascii_case(&name))
                                {
                                    continue;
                                }
                                let fv = self.field_of(&v, &name);
                                let val = self.replaced(&name, &fv, options, env, st)?;
                                items.push(Item { name, val });
                            }
                        }
                    }
                }
            }
        }
        Ok(items)
    }

    fn replaced(
        &self,
        name: &str,
        val: &Val,
        opts: &WildcardOptions,
        env: &Env,
        st: &State,
    ) -> R<Val> {
        for r in &opts.replace {
            let alias = r
                .alias
                .as_ref()
                .map(|a| a.value.clone())
                .or_else(|| r.expr.implicit_name());
            if alias.is_some_and(|a| a.eq_ignore_ascii_case(name)) {
                return self.eval(&r.expr, env, st);
            }
        }
        Ok(val.clone())
    }

    /// The field names of a struct value: from how it was built, or from the declared type of
    /// the column it is read from.
    pub(crate) fn struct_field_names(&self, v: &Val) -> R<Vec<String>> {
        if let Shape::Struct(fields) = &v.shape {
            return Ok(fields.iter().map(|(n, _)| n.clone()).collect());
        }
        let mut names: Option<Vec<String>> = None;
        for n in &v.d {
            let found = match n {
                Node::Origin(Origin::Column { table, path }) => self.declared_fields(table, path),
                Node::Write { id, path } => {
                    let w = self.writes.borrow()[*id].val.clone();
                    let mut cur = w;
                    for p in path {
                        cur = cur.field(p);
                    }
                    match &cur.shape {
                        Shape::Struct(f) => Some(f.iter().map(|(n, _)| n.clone()).collect()),
                        _ => self.struct_field_names(&cur).ok(),
                    }
                }
                _ => None,
            };
            if let Some(f) = found {
                names = Some(f);
                break;
            }
        }
        names.ok_or_else(|| {
            let table =
                v.d.iter()
                    .find_map(|n| match n {
                        Node::Origin(Origin::Column { table, .. }) => Some(table.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| "a struct value".to_string());
            Stop::Input(LineageError::MissingTableSchema {
                table,
                needed_for: "to expand the fields of a struct (`.*`)".to_string(),
                statement: self.where_(),
            })
        })
    }

    pub(crate) fn declared_fields(&self, table: &str, path: &[String]) -> Option<Vec<String>> {
        let cols = self.cat.tables.get(table)?;
        let first = path.first()?;
        let col = cols.iter().find(|c| c.name.eq_ignore_ascii_case(first))?;
        let mut ty = kumosql_sql::parse_data_type(col.data_type.as_deref()?).ok()?;
        for p in &path[1..] {
            ty = match ty {
                DataType::Struct(fields) => {
                    fields
                        .into_iter()
                        .find(|f| {
                            f.name
                                .as_ref()
                                .is_some_and(|n| n.value.eq_ignore_ascii_case(p))
                        })?
                        .data_type
                }
                DataType::Array(inner) => match *inner {
                    DataType::Struct(fields) => {
                        fields
                            .into_iter()
                            .find(|f| {
                                f.name
                                    .as_ref()
                                    .is_some_and(|n| n.value.eq_ignore_ascii_case(p))
                            })?
                            .data_type
                    }
                    _ => return None,
                },
                _ => return None,
            };
        }
        let fields = match ty {
            DataType::Struct(f) => f,
            DataType::Array(inner) => match *inner {
                DataType::Struct(f) => f,
                _ => return None,
            },
            _ => return None,
        };
        Some(
            fields
                .into_iter()
                .enumerate()
                .map(|(k, f)| {
                    f.name
                        .map(|n| n.value)
                        .unwrap_or_else(|| format!("_field_{}", k + 1))
                })
                .collect(),
        )
    }

    /// Keep the rows a condition may let through, recording it as their condition.
    pub(crate) fn filter(
        &self,
        mut rel: Relation,
        cond: Option<&Expr>,
        env: &Env,
        st: &State,
    ) -> R<Relation> {
        let Some(cond) = cond else { return Ok(rel) };
        let schema = rel.schema.clone();
        let mut kept = Vec::new();
        for row in rel.rows.drain(..) {
            let env2 = env.with_frame(schema.clone(), row.clone());
            let (_v, t) = self.truth(cond, &env2, st)?;
            if t == Tri::False {
                continue;
            }
            let mut row = row;
            refine(&mut row, &schema, cond);
            let e = env.with_frame(schema.clone(), row);
            let mut e = self.refine(&e, cond, true, st);
            // the tags of a kept row are those of the condition on rows where it holds
            let (v2, _) = self.truth(cond, &e, st)?;
            let mut row = e.frames.pop().expect("frame").row;
            row.add_cond(&v2.all());
            kept.push(row);
        }
        rel.rows = kept;
        Ok(rel)
    }

    // ------------------------------------------------------------------ FROM

    pub(crate) fn eval_from(&self, items: &[TableWithJoins], env: &Env, st: &State) -> R<Relation> {
        let mut acc: Option<Relation> = None;
        for twj in items {
            let rel = self.eval_twj(twj, acc.as_ref(), env, st)?;
            acc = Some(rel);
        }
        Ok(acc.unwrap_or_default())
    }

    /// One comma-separated item, cross joined to what comes before it (`left`).
    fn eval_twj(
        &self,
        twj: &TableWithJoins,
        left: Option<&Relation>,
        env: &Env,
        st: &State,
    ) -> R<Relation> {
        let mut rel = match left {
            None => self.eval_factor_alone(&twj.relation, env, st)?,
            Some(l) => self.join(
                l.clone(),
                &twj.relation,
                JoinKind::Cross,
                &JoinConstraint::None,
                false,
                env,
                st,
            )?,
        };
        for j in &twj.joins {
            rel = self.join(rel, &j.relation, j.kind, &j.constraint, j.natural, env, st)?;
        }
        Ok(rel)
    }

    pub(crate) fn eval_factor_alone(&self, f: &TableFactor, env: &Env, st: &State) -> R<Relation> {
        let out = self.eval_factor(f, None, env, st)?;
        Ok(Relation::new(
            out.0,
            out.1.into_iter().flat_map(|(_, rows)| rows).collect(),
        ))
    }

    /// A factor's schema and its rows for each left row (index into the left relation; one
    /// entry with index 0 when there is no left or the factor does not read it).
    #[allow(clippy::type_complexity)]
    fn eval_factor(
        &self,
        f: &TableFactor,
        left: Option<&Relation>,
        env: &Env,
        st: &State,
    ) -> R<(Schema, Vec<(Option<usize>, Vec<ARow>)>)> {
        match f {
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => self.eval_unnest(array, alias.as_ref(), with_offset.as_ref(), left, env, st),
            TableFactor::Table {
                name,
                alias,
                system_time,
                ..
            } => {
                // an array path of an earlier item: an implicit UNNEST
                let parts = name.parts();
                if parts.len() >= 2 {
                    let first = parts[0].to_lowercase();
                    let in_left = left.is_some_and(|l| {
                        l.schema.range(&first).is_some()
                            || l.schema.cols.iter().any(|c| c.is(&first))
                    });
                    let in_env = env
                        .frames
                        .iter()
                        .any(|fr| fr.schema.range(&first).is_some());
                    if in_left || in_env {
                        let expr = Expr::CompoundIdentifier(
                            parts.iter().map(|p| Ident::new(p.as_str())).collect(),
                        );
                        let alias = alias
                            .clone()
                            .or_else(|| Some(Ident::new(parts.last().unwrap().as_str())));
                        return self.eval_unnest(&expr, alias.as_ref(), None, left, env, st);
                    }
                }
                if parts.len() == 1 && parts[0].starts_with("__kumo_") {
                    if let Some((_, rel)) = env.ctes.iter().rev().find(|(k, _)| *k == parts[0]) {
                        return Ok(((*rel.schema).clone(), vec![(None, rel.rows.clone())]));
                    }
                }
                let rel = self.read_named(name, system_time.as_ref(), env, st)?;
                let alias = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .unwrap_or_else(|| name.base_name());
                let rel = rel.aliased(Some(&alias));
                Ok(((*rel.schema).clone(), vec![(None, rel.rows)]))
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let rel = self.eval_query(subquery, env, st)?;
                let rel = rel.aliased(alias.as_ref().map(|a| a.value.as_str()));
                Ok(((*rel.schema).clone(), vec![(None, rel.rows)]))
            }
            TableFactor::NestedJoin { table, alias } => {
                let rel = self.eval_twj(table, None, env, st)?;
                let rel = match alias {
                    Some(a) => rel.aliased(Some(&a.value)),
                    None => rel,
                };
                Ok(((*rel.schema).clone(), vec![(None, rel.rows)]))
            }
            TableFactor::TableFunction { function, alias } => {
                let rel = self.eval_table_function(function, left, env, st)?;
                let alias_name = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .unwrap_or_else(|| function.name.base_name());
                let rel = rel.aliased(Some(&alias_name));
                Ok(((*rel.schema).clone(), vec![(None, rel.rows)]))
            }
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                alias,
            } => {
                let input = self.eval_factor_alone(table, env, st)?;
                let rel = self.pivot(input, aggregates, value_column, values, env, st)?;
                let rel = rel.aliased(alias.as_ref().map(|a| a.value.as_str()));
                Ok(((*rel.schema).clone(), vec![(None, rel.rows)]))
            }
            TableFactor::Unpivot {
                table,
                include_nulls,
                value_columns,
                name_column,
                columns,
                alias,
            } => {
                let input = self.eval_factor_alone(table, env, st)?;
                let rel = self.unpivot(
                    input,
                    include_nulls.unwrap_or(false),
                    value_columns,
                    name_column,
                    columns,
                    env,
                    st,
                )?;
                let rel = rel.aliased(alias.as_ref().map(|a| a.value.as_str()));
                Ok(((*rel.schema).clone(), vec![(None, rel.rows)]))
            }
            TableFactor::MatchRecognize { table, spec, alias } => {
                let input = self.eval_factor_alone(table, env, st)?;
                let rel = self.match_recognize(input, spec, env, st)?;
                let rel = rel.aliased(alias.as_ref().map(|a| a.value.as_str()));
                Ok(((*rel.schema).clone(), vec![(None, rel.rows)]))
            }
            TableFactor::Align { table, spec, alias } => {
                let input = self.eval_factor_alone(table, env, st)?;
                let rel = self.align(input, spec, env, st)?;
                let rel = rel.aliased(alias.as_ref().map(|a| a.value.as_str()));
                Ok(((*rel.schema).clone(), vec![(None, rel.rows)]))
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn eval_unnest(
        &self,
        array: &Expr,
        alias: Option<&Ident>,
        with_offset: Option<&Option<Ident>>,
        left: Option<&Relation>,
        env: &Env,
        st: &State,
    ) -> R<(Schema, Vec<(Option<usize>, Vec<ARow>)>)> {
        let mut schema = Schema::default();
        let mut per_left = Vec::new();
        let lefts: Vec<Option<usize>> = match left {
            Some(l) => (0..l.rows.len()).map(Some).collect(),
            None => vec![None],
        };
        let mut shape_fields: Option<Vec<String>> = None;
        let mut first = true;
        for li in lefts {
            let env2 = match (left, li) {
                (Some(l), Some(k)) => env.with_frame(l.schema.clone(), l.rows[k].clone()),
                _ => env.clone(),
            };
            let arr = self.eval(array, &env2, st)?;
            let elem = arr.element();
            if first {
                first = false;
                if alias.is_none() {
                    if let Shape::Struct(fields) = &elem.shape {
                        shape_fields = Some(fields.iter().map(|(n, _)| n.clone()).collect());
                    }
                }
                match (&shape_fields, alias) {
                    (Some(fields), None) => {
                        for f in fields {
                            schema.cols.push(RelCol::new(f, &[]));
                        }
                    }
                    (None, None) => {
                        // fields of an element whose fields are not listed
                        schema.cols.push(RelCol {
                            name: String::new(),
                            quals: Vec::new(),
                            hidden: false,
                        });
                        schema.open.push(OpenSrc {
                            quals: Vec::new(),
                            label: "UNNEST".to_string(),
                            table: None,
                        });
                    }
                    (_, Some(a)) => {
                        schema.cols.push(RelCol::new(&a.value, &[]));
                        schema.ranges.push(Range {
                            name: a.value.to_lowercase(),
                            cols: vec![0],
                            open: None,
                            value: Some(0),
                        });
                    }
                }
                if let Some(off) = with_offset {
                    let name = off
                        .as_ref()
                        .map(|o| o.value.clone())
                        .unwrap_or_else(|| "offset".to_string());
                    schema.cols.push(RelCol::new(&name, &[]));
                }
            }
            let mut vals: Vec<Val> = match (&shape_fields, alias) {
                (Some(fields), None) => fields.iter().map(|f| elem.field(f)).collect(),
                _ => vec![elem.clone()],
            };
            if with_offset.is_some() {
                vals.push(Val {
                    d: arr.d.clone(),
                    i: arr.i.clone(),
                    shape: Shape::Opaque,
                    dom: Dom::NonNull,
                });
            }
            let opens = if schema.open.is_empty() {
                Vec::new()
            } else {
                vec![elem.clone()]
            };
            let row = ARow {
                vals,
                opens,
                rows: Val {
                    d: arr.d.clone(),
                    i: arr.i.clone(),
                    shape: Shape::Opaque,
                    dom: Dom::Any,
                },
                sig: sig_of(("unnest", li)),
            };
            // an array that is always empty has no rows
            let rows = if arr.dom.always_null() {
                Vec::new()
            } else {
                vec![row]
            };
            per_left.push((li, rows));
        }
        Ok((schema, per_left))
    }

    #[allow(clippy::too_many_arguments)]
    fn join(
        &self,
        left: Relation,
        right: &TableFactor,
        kind: JoinKind,
        constraint: &JoinConstraint,
        natural: bool,
        env: &Env,
        st: &State,
    ) -> R<Relation> {
        let (rschema, per_left) = self.eval_factor(right, Some(&left), env, st)?;
        let lschema = left.schema.clone();
        let nl = lschema.cols.len();
        let no = lschema.open.len();
        let mut schema = Schema {
            cols: lschema.cols.clone(),
            open: lschema.open.clone(),
            ranges: lschema.ranges.clone(),
            using: lschema.using.clone(),
        };
        schema.cols.extend(rschema.cols.iter().cloned());
        schema.open.extend(rschema.open.iter().cloned());
        for r in &rschema.ranges {
            schema.ranges.push(Range {
                name: r.name.clone(),
                cols: r.cols.iter().map(|k| k + nl).collect(),
                open: r.open.map(|o| o + no),
                value: r.value.map(|v| v + nl),
            });
        }
        // USING / NATURAL: the joined columns, coalesced
        let mut using: Vec<String> = match constraint {
            JoinConstraint::Using(cols) => cols.iter().map(|c| c.value.clone()).collect(),
            _ => Vec::new(),
        };
        if natural {
            using = lschema
                .names()
                .into_iter()
                .filter(|n| rschema.names().iter().any(|m| m.eq_ignore_ascii_case(n)))
                .collect();
        }
        let mut using_pairs: Vec<(usize, usize, usize)> = Vec::new();
        for u in &using {
            let l = lschema
                .cols
                .iter()
                .rposition(|c| c.is(u) && !c.hidden)
                .or_else(|| {
                    lschema
                        .using
                        .iter()
                        .find(|(n, _)| n.eq_ignore_ascii_case(u))
                        .map(|(_, k)| *k)
                })
                .ok_or_else(|| self.fail(format!("USING column {u} not on the left")))?;
            let r = rschema
                .cols
                .iter()
                .position(|c| c.is(u))
                .ok_or_else(|| self.fail(format!("USING column {u} not on the right")))?
                + nl;
            let k = schema.cols.len();
            schema.cols.push(RelCol {
                name: u.clone(),
                quals: Vec::new(),
                hidden: true,
            });
            schema.cols[l].hidden = true;
            schema.cols[r].hidden = true;
            schema.using.retain(|(n, _)| !n.eq_ignore_ascii_case(u));
            schema.using.push((u.clone(), k));
            using_pairs.push((l, r, k));
        }
        let schema = Rc::new(schema);
        let null_right =
            |_: ()| -> Vec<Val> { rschema.cols.iter().map(|_| Val::empty_null()).collect() };
        let null_left = || -> Vec<Val> { lschema.cols.iter().map(|_| Val::empty_null()).collect() };
        let mut rows = Vec::new();
        let mut right_all: Vec<ARow> = Vec::new();
        for (li, lrow) in left.rows.iter().enumerate() {
            let rrows: Vec<ARow> = per_left
                .iter()
                .filter(|(k, _)| k.is_none() || *k == Some(li))
                .flat_map(|(_, r)| r.iter().cloned())
                .collect();
            if (li == 0 || per_left.iter().all(|(k, _)| k.is_none())) && li == 0 {
                right_all = per_left
                    .iter()
                    .flat_map(|(_, r)| r.iter().cloned())
                    .collect();
            }
            for rrow in &rrows {
                let mut vals = lrow.vals.clone();
                vals.extend(rrow.vals.iter().cloned());
                let mut opens = lrow.opens.clone();
                opens.extend(rrow.opens.iter().cloned());
                for &(l, r, _) in &using_pairs {
                    let v = match kind {
                        JoinKind::Right => vals[r].clone(),
                        _ => vals[l].clone(),
                    };
                    vals.push(v);
                }
                let mut row = ARow {
                    vals,
                    opens,
                    rows: Val {
                        d: lrow.rows.d.union(&rrow.rows.d).cloned().collect(),
                        i: lrow.rows.i.union(&rrow.rows.i).cloned().collect(),
                        shape: Shape::Opaque,
                        dom: Dom::Any,
                    },
                    sig: sig_of((lrow.sig, rrow.sig)),
                };
                let mut keep = true;
                let mut cond = Nodes::new();
                for &(l, r, _) in &using_pairs {
                    cond.extend(row.vals[l].all());
                    cond.extend(row.vals[r].all());
                }
                if let JoinConstraint::On(on) = constraint {
                    let env2 = env.with_frame(schema.clone(), row.clone());
                    let (_v, t) = self.truth(on, &env2, st)?;
                    if t == Tri::False {
                        keep = false;
                    } else {
                        // a joined row's tags are those of ON on the rows where it holds
                        let e = self.refine(&env2, on, true, st);
                        let (v2, _) = self.truth(on, &e, st)?;
                        row = e.frames.last().expect("frame").row.clone();
                        cond.extend(v2.all());
                    }
                }
                if keep {
                    row.add_cond(&cond);
                    rows.push(row);
                }
            }
            if matches!(kind, JoinKind::Left | JoinKind::Full) {
                let mut vals = lrow.vals.clone();
                vals.extend(null_right(()));
                let mut opens = lrow.opens.clone();
                opens.extend(rschema.open.iter().map(|_| Val::default()));
                for &(l, _, _) in &using_pairs {
                    let v = vals[l].clone();
                    vals.push(v);
                }
                rows.push(ARow {
                    vals,
                    opens,
                    rows: lrow.rows.clone(),
                    sig: sig_of((lrow.sig, "pad")),
                });
            }
        }
        if matches!(kind, JoinKind::Right | JoinKind::Full) {
            if left.rows.is_empty() {
                right_all = per_left
                    .iter()
                    .flat_map(|(_, r)| r.iter().cloned())
                    .collect();
            }
            for rrow in &right_all {
                let mut vals = null_left();
                vals.extend(rrow.vals.iter().cloned());
                let mut opens: Vec<Val> = lschema.open.iter().map(|_| Val::default()).collect();
                opens.extend(rrow.opens.iter().cloned());
                for &(_, r, _) in &using_pairs {
                    let v = vals[r].clone();
                    vals.push(v);
                }
                rows.push(ARow {
                    vals,
                    opens,
                    rows: rrow.rows.clone(),
                    sig: sig_of(("pad", rrow.sig)),
                });
            }
        }
        if matches!(kind, JoinKind::Full) {
            // a full join's matched rows: the USING column is either side
            for row in rows.iter_mut() {
                for &(l, r, k) in &using_pairs {
                    if !row.vals[l].dom.always_null() && !row.vals[r].dom.always_null() {
                        row.vals[k] = row.vals[l].clone();
                    }
                }
            }
        }
        Ok(Relation { schema, rows })
    }

    // ------------------------------------------------------------------ tables

    /// The rows a table name reads: a CTE, a table, a view or a wildcard table.
    pub(crate) fn read_named(
        &self,
        name: &ObjectName,
        system_time: Option<&Expr>,
        env: &Env,
        st: &State,
    ) -> R<Relation> {
        let parts = name.parts();
        if parts.len() == 1 {
            let n = parts[0].to_lowercase();
            if let Some((_, rel)) = env.ctes.iter().rev().find(|(k, _)| *k == n) {
                return Ok((**rel).clone());
            }
        }
        if let Some(t) = system_time {
            let v = self.eval(t, env, st)?;
            let _ = v;
        }
        let dotted = name.dotted();
        if dotted.ends_with('*') {
            return self.read_wildcard(name, st);
        }
        let key = self.key_of(name, st);
        let slot = self.slot(&key, st)?;
        self.read_slot(&key, &slot, system_time.is_some(), st)
    }

    pub(crate) fn read_slot(
        &self,
        key: &str,
        slot: &Slot,
        history: bool,
        st: &State,
    ) -> R<Relation> {
        if !slot.exists() {
            return Err(self.fail(format!("table {key} does not exist")));
        }
        if slot.absent {
            self.note_may_raise();
        }
        let mut parts: Vec<Relation> = Vec::new();
        if let Some(t) = &slot.table {
            parts.push(self.table_relation(key, t, history)?);
        }
        for v in &slot.views {
            parts.push(self.view_relation(v, st)?);
        }
        if parts.len() == 1 {
            return Ok(parts.pop().unwrap());
        }
        // a name that is a table on one path and a view on another: the columns by name
        let mut names: Vec<String> = Vec::new();
        for p in &parts {
            for n in p.schema.names() {
                if !names.iter().any(|x| x.eq_ignore_ascii_case(&n)) {
                    names.push(n);
                }
            }
        }
        let mut rows = Vec::new();
        for (k, p) in parts.iter().enumerate() {
            let own = p.schema.names();
            for r in &p.rows {
                rows.push(ARow {
                    vals: names
                        .iter()
                        .map(|n| {
                            own.iter()
                                .position(|x| x.eq_ignore_ascii_case(n))
                                .map(|i| r.vals[i].clone())
                                .unwrap_or_else(Val::empty_null)
                        })
                        .collect(),
                    opens: Vec::new(),
                    rows: r.rows.clone(),
                    sig: sig_of((k, r.sig)),
                });
            }
        }
        Ok(Relation::named(&names, rows))
    }

    pub(crate) fn table_relation(&self, key: &str, t: &TableObj, history: bool) -> R<Relation> {
        let groups = if history { &t.history } else { &t.groups };
        let groups: Vec<&crate::state::RowGroup> = if history {
            let mut g: Vec<&crate::state::RowGroup> = groups.iter().collect();
            for cur in &t.groups {
                if !g.iter().any(|x| x.id == cur.id) {
                    g.push(cur);
                }
            }
            g
        } else {
            groups.iter().collect()
        };
        match &t.columns {
            None => {
                let schema = Schema {
                    cols: pseudo_columns(t)
                        .into_iter()
                        .map(|n| RelCol {
                            name: n,
                            quals: Vec::new(),
                            hidden: true,
                        })
                        .collect(),
                    open: vec![OpenSrc {
                        quals: Vec::new(),
                        label: key.to_string(),
                        table: Some(key.to_string()),
                    }],
                    ranges: Vec::new(),
                    using: Vec::new(),
                };
                let rows = groups
                    .iter()
                    .map(|g| {
                        let table = g.open.clone().unwrap_or_else(|| key.to_string());
                        ARow {
                            vals: schema
                                .cols
                                .iter()
                                .map(|c| pseudo_value(&table, &c.name))
                                .collect(),
                            opens: vec![Val::origin(Origin::Column {
                                table,
                                path: Vec::new(),
                            })],
                            rows: g.rows.clone(),
                            sig: g.id,
                        }
                    })
                    .collect();
                Ok(Relation::new(schema, rows))
            }
            Some(cols) => {
                let mut schema = Schema {
                    cols: cols.iter().map(|c| RelCol::new(&c.name, &[])).collect(),
                    ..Schema::default()
                };
                let pseudo = pseudo_columns(t);
                for p in &pseudo {
                    schema.cols.push(RelCol {
                        name: p.clone(),
                        quals: Vec::new(),
                        hidden: true,
                    });
                }
                let rows = groups
                    .iter()
                    .map(|g| {
                        let mut vals: Vec<Val> = cols
                            .iter()
                            .map(|c| g.col(&c.name).unwrap_or_else(Val::empty_null))
                            .collect();
                        let origin_table = g.open.clone().unwrap_or_else(|| key.to_string());
                        for p in &pseudo {
                            vals.push(pseudo_value(&origin_table, p));
                        }
                        ARow {
                            vals,
                            opens: Vec::new(),
                            rows: g.rows.clone(),
                            sig: g.id,
                        }
                    })
                    .collect();
                Ok(Relation::new(schema, rows))
            }
        }
    }

    fn view_relation(&self, v: &crate::state::ViewObj, st: &State) -> R<Relation> {
        let depth = self.view_depth.get();
        if depth > 64 {
            return Err(self.fail(format!("view {} reads itself", v.name)));
        }
        self.view_depth.set(depth + 1);
        self.defaults
            .borrow_mut()
            .push((v.default_project.clone(), v.default_dataset.clone()));
        let env = Env {
            no_vars: true,
            ..Env::default()
        };
        let result = self.eval_query(&v.query, &env, st);
        self.defaults.borrow_mut().pop();
        self.view_depth.set(depth);
        let mut rel = result?;
        if !v.columns.is_empty() {
            let names: Vec<String> = v.columns.clone();
            rel = Relation::named(&names, rel.rows);
        }
        Ok(rel)
    }

    fn read_wildcard(&self, name: &ObjectName, st: &State) -> R<Relation> {
        let pattern = self.key_of(name, st);
        let prefix = pattern.trim_end_matches('*').to_string();
        let mut keys: BTreeSet<String> = BTreeSet::new();
        for (k, s) in &st.slots {
            if k.starts_with(&prefix) && s.exists() {
                keys.insert(k.clone());
            }
        }
        for k in self.cat.tables.keys().chain(self.cat.views.keys()) {
            if k.starts_with(&prefix) && !st.slots.get(k).is_some_and(|s| !s.exists()) {
                keys.insert(k.clone());
            }
        }
        if keys.is_empty() {
            return Err(Stop::Input(LineageError::MissingTableSchema {
                table: pattern,
                needed_for: "to know which tables the wildcard reads".to_string(),
                statement: self.where_(),
            }));
        }
        let mut names: Vec<String> = Vec::new();
        let mut parts = Vec::new();
        for k in &keys {
            let slot = self.slot(k, st)?;
            let rel = self.read_slot(k, &slot, false, st)?;
            if !rel.schema.open.is_empty() {
                return Err(Stop::Input(LineageError::MissingTableSchema {
                    table: k.clone(),
                    needed_for: "to read it through a wildcard table".to_string(),
                    statement: self.where_(),
                }));
            }
            for n in rel.schema.names() {
                if !names.iter().any(|x| x.eq_ignore_ascii_case(&n)) {
                    names.push(n);
                }
            }
            parts.push((k.clone(), rel));
        }
        let mut schema = Schema {
            cols: names.iter().map(|n| RelCol::new(n, &[])).collect(),
            ..Schema::default()
        };
        schema.cols.push(RelCol {
            name: "_TABLE_SUFFIX".to_string(),
            quals: Vec::new(),
            hidden: true,
        });
        let mut rows = Vec::new();
        for (k, rel) in parts {
            let own = rel.schema.names();
            for r in rel.rows {
                let mut vals: Vec<Val> = names
                    .iter()
                    .map(|n| {
                        own.iter()
                            .position(|x| x.eq_ignore_ascii_case(n))
                            .map(|i| r.vals[i].clone())
                            .unwrap_or_else(Val::empty_null)
                    })
                    .collect();
                let suffix = k[prefix.len()..].to_string();
                let mut sv = Val::origin(Origin::Column {
                    table: k.clone(),
                    path: vec!["_table_suffix".to_string()],
                });
                sv.dom = Dom::constant(kumosql_sql::quote_string_literal(&suffix));
                vals.push(sv);
                rows.push(ARow {
                    vals,
                    opens: Vec::new(),
                    rows: r.rows,
                    sig: sig_of((&k, r.sig)),
                });
            }
        }
        Ok(Relation::new(schema, rows))
    }

    // ------------------------------------------------------------------ table functions

    fn eval_table_function(
        &self,
        f: &Function,
        left: Option<&Relation>,
        env: &Env,
        st: &State,
    ) -> R<Relation> {
        let _ = left;
        let parts = f.name.parts();
        let upper = f.upper_name();
        // a user table function
        let def = if parts.len() == 1 {
            st.functions.get(&parts[0].to_lowercase()).cloned()
        } else if crate::expr::BUILTIN_NAMESPACES.contains(&parts[0].to_ascii_uppercase().as_str())
        {
            None
        } else {
            let key = self.key_of(&f.name, st);
            match st.functions.get(&key).cloned() {
                Some(d) => Some(d),
                None => match self.catalog_routine(&key)? {
                    Some(crate::interp::Routine::Function(d)) => Some(d),
                    _ => {
                        return Err(Stop::Input(LineageError::MissingRoutine {
                            routine: key,
                            statement: self.where_(),
                        }))
                    }
                },
            }
        };
        if let Some(def) = def {
            if let crate::state::FunctionDef::Table { params, query } = &*def {
                let mut env2 = Env {
                    no_vars: true,
                    ..Env::default()
                };
                for ((pname, is_table), arg) in params.iter().zip(&f.args) {
                    match (is_table, arg) {
                        (true, FunctionArg::Table(t)) => {
                            let rel = self.read_named(t, None, env, st)?;
                            env2.ctes.push((pname.to_lowercase(), Rc::new(rel)));
                        }
                        (_, FunctionArg::Expr(e)) => {
                            let v = self.eval(e, env, st)?;
                            env2.locals.push((pname.to_lowercase(), v));
                        }
                        _ => {}
                    }
                }
                return self.eval_query(query, &env2, st);
            }
        }
        match upper.as_str() {
            "APPENDS" | "CHANGES" => {
                let t = f.args.iter().find_map(|a| match a {
                    FunctionArg::Table(t) => Some(t.clone()),
                    _ => None,
                });
                let t = t.ok_or_else(|| self.fail(format!("{upper} needs a TABLE argument")))?;
                let rel = self.read_named(&t, None, env, st)?;
                let key = self.key_of(&t, st);
                let mut schema = (*rel.schema).clone();
                for p in ["_CHANGE_TYPE", "_CHANGE_TIMESTAMP"] {
                    schema.cols.push(RelCol::new(p, &[]));
                }
                let rows = rel
                    .rows
                    .into_iter()
                    .map(|mut r| {
                        for p in ["_change_type", "_change_timestamp"] {
                            r.vals.push(Val::origin(Origin::Column {
                                table: key.clone(),
                                path: vec![p.to_string()],
                            }));
                        }
                        r
                    })
                    .collect();
                for a in &f.args {
                    if let FunctionArg::Expr(e) = a {
                        self.eval(e, env, st)?;
                    }
                }
                Ok(Relation::new(schema, rows))
            }
            "EXTERNAL_QUERY" => {
                let mut label = String::from("external_query");
                for a in &f.args {
                    if let FunctionArg::Expr(e) = a {
                        let v = self.eval(e, env, st)?;
                        if let Some(c) = v.dom.consts() {
                            for t in c {
                                label.push(':');
                                label.push_str(
                                    &crate::fold::string_value(t).unwrap_or_else(|| t.clone()),
                                );
                            }
                        }
                    }
                }
                Ok(open_relation(&label))
            }
            _ if upper.starts_with("ML.")
                || upper.starts_with("AI.")
                || upper == "VECTOR_SEARCH" =>
            {
                // the input table's columns pass through; the rest is computed by the model
                // from them
                let mut model = String::new();
                let mut input: Option<Relation> = None;
                for a in &f.args {
                    match a {
                        FunctionArg::Model(m) => model = self.key_of(m, st),
                        FunctionArg::Table(t) if input.is_none() => {
                            input = Some(self.read_named(t, None, env, st)?)
                        }
                        FunctionArg::Expr(Expr::Subquery(q)) if input.is_none() => {
                            input = Some(self.eval_query(q, env, st)?)
                        }
                        FunctionArg::Expr(e) => {
                            self.eval(e, env, st)?;
                        }
                        _ => {}
                    }
                }
                let input = input.unwrap_or_else(|| {
                    Relation::named(
                        &[],
                        vec![ARow {
                            vals: Vec::new(),
                            opens: Vec::new(),
                            rows: Val::default(),
                            sig: 0,
                        }],
                    )
                });
                let mut schema = (*input.schema).clone();
                schema.open.push(OpenSrc {
                    quals: Vec::new(),
                    label: format!("{upper}({model})"),
                    table: Some(model.clone()),
                });
                let rows = input
                    .rows
                    .into_iter()
                    .map(|mut r| {
                        r.opens.push(Val::origin(Origin::Column {
                            table: model.clone(),
                            path: Vec::new(),
                        }));
                        r
                    })
                    .collect();
                Ok(Relation::new(schema, rows))
            }
            _ => Err(Stop::Input(LineageError::MissingRoutine {
                routine: f.name.dotted(),
                statement: self.where_(),
            })),
        }
    }

    // ------------------------------------------------------------------ PIVOT / UNPIVOT

    fn pivot(
        &self,
        input: Relation,
        aggregates: &[ExprWithAlias],
        value_column: &Expr,
        values: &[ExprWithAlias],
        env: &Env,
        st: &State,
    ) -> R<Relation> {
        // grouping columns: every input column the aggregates and the value column do not read
        let mut used: BTreeSet<String> = BTreeSet::new();
        for a in aggregates {
            collect_names(&a.expr, &mut used);
        }
        collect_names(value_column, &mut used);
        let schema = input.schema.clone();
        let group: Vec<(usize, String)> = schema
            .visible()
            .filter(|(_, c)| !used.contains(&c.name.to_lowercase()))
            .map(|(k, c)| (k, c.name.clone()))
            .collect();
        let mut names: Vec<String> = group.iter().map(|(_, n)| n.clone()).collect();
        for v in values {
            let vname = v
                .alias
                .as_ref()
                .map(|a| a.value.clone())
                .unwrap_or_else(|| pivot_name(&v.expr));
            for a in aggregates {
                names.push(match &a.alias {
                    Some(al) => format!("{}_{}", al.value, vname),
                    _ => vname.clone(),
                });
            }
        }
        let mut rows = Vec::new();
        for row in &input.rows {
            let env2 = env.with_frame(schema.clone(), row.clone());
            let mut keys = Nodes::new();
            for (k, _) in &group {
                keys.extend(row.vals[*k].all());
            }
            let vc = self.eval(value_column, &env2, st)?;
            let mut vals: Vec<Val> = group.iter().map(|(k, _)| row.vals[*k].clone()).collect();
            for v in values {
                let lit = self.eval(&v.expr, &env2, st)?;
                let eq = Expr::binary(value_column.clone(), BinaryOperator::Eq, v.expr.clone());
                let matches = self
                    .fold_node(&eq, &[&vc, &lit])
                    .map(|d| {
                        Tri::of(&Val {
                            dom: d,
                            ..Val::default()
                        })
                    })
                    .unwrap_or(Tri::Maybe);
                for a in aggregates {
                    let mut env3 = env2.clone();
                    let mut k2 = keys.clone();
                    k2.extend(vc.all());
                    k2.extend(lit.all());
                    env3.agg = Some(Rc::new(AggCtx {
                        keys: k2,
                        empty: false,
                    }));
                    if matches == Tri::False {
                        vals.push(Val::empty_null());
                        continue;
                    }
                    vals.push(self.eval(&a.expr, &env3, st)?);
                }
            }
            rows.push(ARow {
                vals,
                opens: Vec::new(),
                rows: row.rows.clone(),
                sig: row.sig,
            });
        }
        Ok(Relation::named(&names, rows))
    }

    #[allow(clippy::too_many_arguments)]
    fn unpivot(
        &self,
        input: Relation,
        include_nulls: bool,
        value_columns: &[Ident],
        name_column: &Ident,
        columns: &[UnpivotColumns],
        env: &Env,
        st: &State,
    ) -> R<Relation> {
        let _ = (env, st);
        let schema = input.schema.clone();
        let mut used: BTreeSet<String> = BTreeSet::new();
        for c in columns {
            for i in &c.columns {
                used.insert(i.value.to_lowercase());
            }
        }
        let keep: Vec<(usize, String)> = schema
            .visible()
            .filter(|(_, c)| !used.contains(&c.name.to_lowercase()))
            .map(|(k, c)| (k, c.name.clone()))
            .collect();
        let mut names: Vec<String> = keep.iter().map(|(_, n)| n.clone()).collect();
        names.push(name_column.value.clone());
        for v in value_columns {
            names.push(v.value.clone());
        }
        let mut rows = Vec::new();
        for row in &input.rows {
            for (k, group) in columns.iter().enumerate() {
                let mut vals: Vec<Val> = keep.iter().map(|(i, _)| row.vals[*i].clone()).collect();
                let label = match &group.alias {
                    Some(e) => kumosql_sql::printer::expr_to_sql(e),
                    None => kumosql_sql::quote_string_literal(
                        &group
                            .columns
                            .iter()
                            .map(|c| c.value.clone())
                            .collect::<Vec<_>>()
                            .join("_"),
                    ),
                };
                vals.push(Val::constant(&label));
                let mut cond = Nodes::new();
                for c in &group.columns {
                    let i = schema
                        .cols
                        .iter()
                        .position(|x| x.is(&c.value))
                        .ok_or_else(|| {
                            self.fail(format!("UNPIVOT column {} not found", c.value))
                        })?;
                    let v = row.vals[i].clone();
                    if !include_nulls {
                        cond.extend(v.all());
                    }
                    vals.push(v);
                }
                let mut r = ARow {
                    vals,
                    opens: Vec::new(),
                    rows: row.rows.clone(),
                    sig: sig_of((row.sig, k)),
                };
                r.add_cond(&cond);
                rows.push(r);
            }
        }
        Ok(Relation::named(&names, rows))
    }

    fn match_recognize(
        &self,
        input: Relation,
        spec: &MatchRecognize,
        env: &Env,
        st: &State,
    ) -> R<Relation> {
        let schema = input.schema.clone();
        // pattern variables qualify the input columns
        let mut vschema = (*schema).clone();
        for v in spec.variables() {
            vschema.ranges.push(Range {
                name: v.value.to_lowercase(),
                cols: (0..schema.cols.len()).collect(),
                open: if schema.open.is_empty() {
                    None
                } else {
                    Some(0)
                },
                value: None,
            });
        }
        let vschema = Rc::new(vschema);
        let mut names: Vec<String> = Vec::new();
        for p in &spec.partition_by {
            names.push(p.implicit_name().unwrap_or_default());
        }
        for (_, n) in &spec.measures {
            names.push(n.value.clone());
        }
        let mut rows = Vec::new();
        for row in &input.rows {
            let mut env2 = env.with_frame(vschema.clone(), row.clone());
            let mut cond = Nodes::new();
            for e in &spec.partition_by {
                cond.extend(self.eval(e, &env2, st)?.all());
            }
            for o in &spec.order_by {
                cond.extend(self.eval(&o.expr, &env2, st)?.all());
            }
            for (_, d) in &spec.define {
                cond.extend(self.eval(d, &env2, st)?.all());
            }
            env2.agg = Some(Rc::new(AggCtx {
                keys: cond.clone(),
                empty: false,
            }));
            let mut vals = Vec::new();
            for p in &spec.partition_by {
                vals.push(self.eval(p, &env2, st)?);
            }
            for (m, _) in &spec.measures {
                let mut v = self.eval(m, &env2, st)?;
                v.add_i(&cond);
                vals.push(v);
            }
            let mut r = ARow {
                vals,
                opens: Vec::new(),
                rows: row.rows.clone(),
                sig: row.sig,
            };
            r.add_cond(&cond);
            rows.push(r);
        }
        Ok(Relation::named(&names, rows))
    }

    fn align(&self, input: Relation, spec: &Align, env: &Env, st: &State) -> R<Relation> {
        // every expression of the clause decides the aligned rows; the columns pass through
        let schema = input.schema.clone();
        let mut out = input.clone();
        for row in out.rows.iter_mut() {
            let env2 = env.with_frame(schema.clone(), row.clone());
            let mut cond = Nodes::new();
            for e in spec.exprs() {
                cond.extend(self.eval(e, &env2, st)?.all());
            }
            row.add_cond(&cond);
        }
        Ok(out)
    }

    // ------------------------------------------------------------------ pipe operators

    fn eval_pipe(
        &self,
        op: &PipeOperator,
        rel: Relation,
        env: &Env,
        st: &State,
        pending_order: &mut Vec<OrderByExpr>,
    ) -> R<Relation> {
        match op {
            PipeOperator::Where(e) => self.filter(rel, Some(e), env, st),
            PipeOperator::Select {
                items, select_as, ..
            } => {
                let mut s = Select::new(items.clone());
                s.select_as = *select_as;
                self.project(rel, &s, env, st)
            }
            PipeOperator::Extend(items) | PipeOperator::Window(items) => {
                let mut all = vec![SelectItem::Wildcard(WildcardOptions::default())];
                all.extend(items.iter().cloned());
                let s = Select::new(all);
                let keep_ranges = rel.schema.ranges.clone();
                let n = rel.schema.cols.len();
                let mut out = self.project(rel, &s, env, st)?;
                let mut schema = (*out.schema).clone();
                for r in keep_ranges {
                    if r.cols.iter().all(|&k| k < n) {
                        schema.ranges.push(r);
                    }
                }
                out.schema = Rc::new(schema);
                Ok(out)
            }
            PipeOperator::Set(assignments) => {
                let schema = rel.schema.clone();
                let mut out = rel.clone();
                for row in out.rows.iter_mut() {
                    let env2 = env.with_frame(schema.clone(), row.clone());
                    for a in assignments {
                        let v = self.eval(&a.value, &env2, st)?;
                        let name = &a.target.last().map(|i| i.value.clone()).unwrap_or_default();
                        if let Some(k) = schema.cols.iter().rposition(|c| c.is(name)) {
                            row.vals[k] = v;
                        }
                    }
                }
                Ok(out)
            }
            PipeOperator::Drop(names) => {
                let mut schema = (*rel.schema).clone();
                for n in names {
                    for c in schema.cols.iter_mut() {
                        if c.is(&n.value) {
                            c.hidden = true;
                            c.name = String::new();
                        }
                    }
                }
                Ok(Relation {
                    schema: Rc::new(schema),
                    rows: rel.rows,
                })
            }
            PipeOperator::Rename(pairs) => {
                let mut schema = (*rel.schema).clone();
                for (from, to) in pairs {
                    for c in schema.cols.iter_mut() {
                        if c.is(&from.value) {
                            c.name = to.value.clone();
                        }
                    }
                }
                Ok(Relation {
                    schema: Rc::new(schema),
                    rows: rel.rows,
                })
            }
            PipeOperator::As(alias) => {
                let names = rel.schema.names();
                let rows = rel
                    .rows
                    .iter()
                    .map(|r| {
                        let vals = rel
                            .schema
                            .cols
                            .iter()
                            .zip(&r.vals)
                            .filter(|(c, _)| !c.hidden)
                            .map(|(_, v)| v.clone())
                            .collect();
                        ARow {
                            vals,
                            opens: Vec::new(),
                            rows: r.rows.clone(),
                            sig: r.sig,
                        }
                    })
                    .collect();
                Ok(Relation::named(&names, rows).aliased(Some(&alias.value)))
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                let mut projection: Vec<SelectItem> = Vec::new();
                for g in group_by {
                    projection.push(SelectItem::Expr {
                        expr: g.expr.clone(),
                        alias: g.alias.clone(),
                    });
                }
                for i in items {
                    projection.push(SelectItem::Expr {
                        expr: i.expr.clone(),
                        alias: i.alias.clone(),
                    });
                }
                let mut s = Select::new(projection);
                s.group_by = if group_by.is_empty() {
                    None
                } else {
                    Some(GroupBy::Items(
                        group_by
                            .iter()
                            .map(|g| GroupByItem::Expr(g.expr.clone()))
                            .collect(),
                    ))
                };
                if group_by.is_empty() {
                    // an aggregate over every row: make sure it is read as one
                    s.projection.push(SelectItem::Expr {
                        expr: Expr::function("COUNT", vec![]),
                        alias: Some(Ident::new("__kumo_count")),
                    });
                    let mut out = self.project_aggregate(rel, &s, env, st)?;
                    let mut schema = (*out.schema).clone();
                    schema.cols.pop();
                    for r in out.rows.iter_mut() {
                        r.vals.pop();
                    }
                    out.schema = Rc::new(schema);
                    return Ok(out);
                }
                self.project_aggregate(rel, &s, env, st)
            }
            PipeOperator::Join(j) => {
                self.join(rel, &j.relation, j.kind, &j.constraint, j.natural, env, st)
            }
            PipeOperator::OrderBy(o) => {
                *pending_order = o.clone();
                Ok(rel)
            }
            PipeOperator::Limit(l) => {
                let mut rel = rel;
                if matches!(&l.count, Expr::Literal(Literal::Int(n)) if n.trim() == "0") {
                    rel.rows.clear();
                }
                let order = std::mem::take(pending_order);
                if !order.is_empty() {
                    self.order_conditions(&mut rel, &order, env, st)?;
                }
                Ok(rel)
            }
            PipeOperator::SetOperation {
                op,
                mode,
                corresponding,
                queries,
                ..
            } => {
                let mut rights = Vec::new();
                for q in queries {
                    rights.push(self.eval_query(q, env, st)?);
                }
                let left = Relation::named(&rel.schema.names(), visible_rows(&rel));
                self.set_operation(*op, *mode, corresponding.as_ref(), left, rights)
            }
            PipeOperator::Call { function, alias } => {
                // the relation so far is the table argument
                let mut env2 = env.clone();
                env2.ctes
                    .push(("__kumo_pipe_input".to_string(), Rc::new(rel)));
                let mut f = function.clone();
                f.args.insert(
                    0,
                    FunctionArg::Table(ObjectName::new(["__kumo_pipe_input"])),
                );
                let out = self.eval_table_function(&f, None, &env2, st)?;
                Ok(out.aliased(alias.as_ref().map(|a| a.value.as_str())))
            }
            PipeOperator::Distinct | PipeOperator::TableSample(_) => Ok(rel),
            PipeOperator::Pivot {
                aggregates,
                value_column,
                values,
                alias,
            } => {
                let out = self.pivot(rel, aggregates, value_column, values, env, st)?;
                Ok(out.aliased(alias.as_ref().map(|a| a.value.as_str())))
            }
            PipeOperator::Unpivot {
                include_nulls,
                value_columns,
                name_column,
                columns,
                alias,
            } => {
                let out = self.unpivot(
                    rel,
                    include_nulls.unwrap_or(false),
                    value_columns,
                    name_column,
                    columns,
                    env,
                    st,
                )?;
                Ok(out.aliased(alias.as_ref().map(|a| a.value.as_str())))
            }
            PipeOperator::Assert { condition, payload } => {
                let schema = rel.schema.clone();
                for row in &rel.rows {
                    let env2 = env.with_frame(schema.clone(), row.clone());
                    let (_, t) = self.truth(condition, &env2, st)?;
                    if t != Tri::True {
                        self.note_may_raise();
                    }
                    for p in payload {
                        self.eval(p, &env2, st)?;
                    }
                }
                Ok(rel)
            }
            PipeOperator::MatchRecognize { spec, alias } => {
                let out = self.match_recognize(rel, spec, env, st)?;
                Ok(out.aliased(alias.as_ref().map(|a| a.value.as_str())))
            }
            PipeOperator::Align { spec, alias } => {
                let out = self.align(rel, spec, env, st)?;
                Ok(out.aliased(alias.as_ref().map(|a| a.value.as_str())))
            }
        }
    }

    /// A `SELECT` over an already evaluated relation (pipe `SELECT` / `EXTEND`).
    /// The row (as `env`'s last frame) split on each atom whose truth it does not decide:
    /// the rows where it holds and those where it does not, each narrowed accordingly.
    fn split_row(&self, env: Env, atoms: &[Expr], st: &State) -> R<Vec<Env>> {
        let mut out = vec![env];
        for a in atoms {
            let mut next = Vec::new();
            for e in out {
                let (_, t) = self.truth(a, &e, st)?;
                if t != Tri::Maybe || next.len() >= 16 {
                    next.push(e);
                    continue;
                }
                let pos = self.refine(&e, a, true, st);
                let neg = self.refine(&e, a, false, st);
                let same = |x: &Env| {
                    x.frames.last().zip(e.frames.last()).is_some_and(|(p, q)| {
                        p.row
                            .vals
                            .iter()
                            .zip(&q.row.vals)
                            .all(|(u, v)| u.dom == v.dom)
                    })
                };
                if same(&pos) && same(&neg) {
                    next.push(e);
                    continue;
                }
                let mut kept = 0;
                if self.truth(a, &pos, st)?.1 != Tri::False {
                    next.push(pos);
                    kept += 1;
                }
                if self.truth(a, &neg, st)?.1 != Tri::True {
                    next.push(neg);
                    kept += 1;
                }
                if kept == 0 {
                    next.push(e);
                }
            }
            out = next;
        }
        Ok(out)
    }

    fn project(&self, rel: Relation, s: &Select, env: &Env, st: &State) -> R<Relation> {
        let aggregated = s.projection.iter().any(|i| match i {
            SelectItem::Expr { expr, .. } => has_aggregate(expr),
            _ => false,
        });
        if aggregated {
            return self.project_aggregate(rel, s, env, st);
        }
        let schema = rel.schema.clone();
        let mut rows = Vec::new();
        let mut names = Vec::new();
        for row in &rel.rows {
            let env2 = env.with_frame(schema.clone(), row.clone());
            let items = self.eval_items(s, &env2, st)?;
            names = items.iter().map(|i| i.name.clone()).collect();
            rows.push(ARow {
                vals: items.into_iter().map(|i| i.val).collect(),
                opens: Vec::new(),
                rows: row.rows.clone(),
                sig: row.sig,
            });
        }
        if rel.rows.is_empty() {
            names = self.item_names(s, &schema)?;
        }
        Ok(Relation::named(&names, rows))
    }

    fn project_aggregate(&self, rel: Relation, s: &Select, env: &Env, st: &State) -> R<Relation> {
        // evaluate as `SELECT ... FROM (the relation)`
        let mut env2 = env.clone();
        env2.ctes.push(("__kumo_rel".to_string(), Rc::new(rel)));
        let mut s2 = s.clone();
        s2.from = vec![TableWithJoins::table(ObjectName::new(["__kumo_rel"]))];
        // the relation keeps its own range variables: read it directly instead
        self.eval_select_over(&s2, env2, st)
    }

    fn eval_select_over(&self, s: &Select, env: Env, st: &State) -> R<Relation> {
        self.eval_select(s, &env, st, &[])
    }
}

fn open_relation(label: &str) -> Relation {
    Relation::new(
        Schema {
            cols: Vec::new(),
            open: vec![OpenSrc {
                quals: Vec::new(),
                label: label.to_string(),
                table: Some(label.to_string()),
            }],
            ranges: Vec::new(),
            using: Vec::new(),
        },
        vec![ARow {
            vals: Vec::new(),
            opens: vec![Val::origin(Origin::Column {
                table: label.to_string(),
                path: Vec::new(),
            })],
            rows: Val::origin(Origin::Rows {
                table: label.to_string(),
            }),
            sig: sig_of(label),
        }],
    )
}

fn visible_rows(rel: &Relation) -> Vec<ARow> {
    rel.rows
        .iter()
        .map(|r| ARow {
            vals: rel
                .schema
                .cols
                .iter()
                .zip(&r.vals)
                .filter(|(c, _)| !c.hidden)
                .map(|(_, v)| v.clone())
                .collect(),
            opens: Vec::new(),
            rows: r.rows.clone(),
            sig: r.sig,
        })
        .collect()
}

/// Pseudo-columns of a table that existed before the script.
fn pseudo_columns(t: &TableObj) -> Vec<String> {
    let mut out = Vec::new();
    if t.preexisting {
        out.push("_PARTITIONTIME".to_string());
        out.push("_PARTITIONDATE".to_string());
    }
    if t.uris.is_some() {
        out.push("_FILE_NAME".to_string());
    }
    out
}

fn pseudo_value(table: &str, name: &str) -> Val {
    Val::origin(Origin::Column {
        table: table.to_string(),
        path: vec![name.to_lowercase()],
    })
}

fn pivot_name(e: &Expr) -> String {
    match e {
        Expr::Literal(Literal::String(s)) => s.value.clone(),
        Expr::Literal(l) => {
            let t = crate::expr::lit_text(l);
            format!("_{t}")
        }
        other => other.implicit_name().unwrap_or_default(),
    }
}

fn collect_names(e: &Expr, out: &mut BTreeSet<String>) {
    e.walk_shallow(&mut |x| {
        if let Some(parts) = x.column_parts() {
            if let Some(last) = parts.last() {
                out.insert(last.to_lowercase());
            }
            if let Some(first) = parts.first() {
                out.insert(first.to_lowercase());
            }
        }
        true
    });
}

pub(crate) fn ordinal(e: &Expr) -> Option<usize> {
    match e {
        Expr::Literal(Literal::Int(n)) => n.trim().parse().ok(),
        _ => None,
    }
}

fn is_plain_column(e: &Expr, name: &str) -> bool {
    matches!(e, Expr::Identifier(i) if i.value.eq_ignore_ascii_case(name))
}

/// Whether `e` has an aggregate at its own level (not inside a subquery or a window).
pub(crate) fn has_aggregate(e: &Expr) -> bool {
    let mut found = false;
    e.walk_shallow(&mut |x| {
        if let Expr::Function(f) = x {
            let n = f.upper_name();
            let n = n.strip_prefix("SAFE.").unwrap_or(&n);
            if f.over.is_none() && AGGREGATES.contains(&n) {
                found = true;
                return false;
            }
        }
        true
    });
    found
}

/// Whether `q` reads the relation `name` anywhere.
fn reads_name(q: &Query, name: &str) -> bool {
    let text = kumosql_sql::printer::query_to_sql(q).to_lowercase();
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|w| w == name)
}

/// Narrow what a row's columns can be from a condition it passed (`a = 1`, `a IS NOT NULL`).
fn refine(row: &mut ARow, schema: &Schema, cond: &Expr) {
    for c in crate::query::conjuncts(cond) {
        match c {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } => {
                let (col, lit) = match (&**left, &**right) {
                    (Expr::Identifier(i), Expr::Literal(l))
                    | (Expr::Literal(l), Expr::Identifier(i)) => (i, l),
                    _ => continue,
                };
                if matches!(lit, Literal::Null) {
                    continue;
                }
                let hits: Vec<usize> = schema
                    .cols
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.is(&col.value))
                    .map(|(k, _)| k)
                    .collect();
                if hits.len() == 1 {
                    let text = crate::expr::lit_text(lit);
                    let v = &mut row.vals[hits[0]];
                    let allowed = match &v.dom {
                        Dom::Consts(c) => c.contains(&text),
                        _ => true,
                    };
                    if allowed {
                        v.dom = Dom::constant(text);
                    }
                }
            }
            Expr::IsNull {
                expr,
                negated: true,
            } => {
                if let Expr::Identifier(i) = &**expr {
                    let hits: Vec<usize> = schema
                        .cols
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.is(&i.value))
                        .map(|(k, _)| k)
                        .collect();
                    if hits.len() == 1 {
                        let v = &mut row.vals[hits[0]];
                        v.dom = v.dom.non_null();
                    }
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn conjuncts(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let mut v = conjuncts(left);
            v.extend(conjuncts(right));
            v
        }
        Expr::Nested(inner) => conjuncts(inner),
        other => vec![other],
    }
}

/// The simple conditions (NULL tests and comparisons on columns) that CASE, IF, COALESCE and
/// IFNULL in a SELECT list choose on, at most four.
fn split_atoms(s: &Select) -> Vec<Expr> {
    fn leaves(e: &Expr, out: &mut Vec<Expr>) {
        match crate::interp::strip_nested(e) {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And | BinaryOperator::Or,
                right,
            } => {
                leaves(left, out);
                leaves(right, out);
            }
            x @ (Expr::IsNull { .. } | Expr::BinaryOp { .. }) => {
                let mut simple = true;
                x.walk_shallow(&mut |y| {
                    if matches!(
                        y,
                        Expr::Subquery(_) | Expr::Exists { .. } | Expr::Function(_)
                    ) {
                        simple = false;
                    }
                    true
                });
                let mut has_col = false;
                x.walk_shallow(&mut |y| {
                    if y.column_parts().is_some_and(|p| p.len() >= 2) {
                        has_col = true;
                    }
                    true
                });
                if simple && has_col && !out.contains(x) {
                    out.push(x.clone());
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for item in &s.projection {
        let SelectItem::Expr { expr, .. } = item else {
            continue;
        };
        let mut windowed = false;
        expr.walk_shallow(&mut |x| {
            if let Expr::Function(f) = x {
                if f.over.is_some() {
                    windowed = true;
                }
                match f.upper_name().as_str() {
                    "IF" => {
                        if let Some(FunctionArg::Expr(c)) = f.args.first() {
                            leaves(c, &mut out);
                        }
                    }
                    "COALESCE" | "IFNULL" => {
                        if let Some(FunctionArg::Expr(c)) = f.args.first() {
                            leaves(
                                &Expr::IsNull {
                                    expr: Box::new(c.clone()),
                                    negated: false,
                                },
                                &mut out,
                            );
                        }
                    }
                    _ => {}
                }
            }
            if let Expr::Case {
                operand: None,
                branches,
                ..
            } = x
            {
                for b in branches {
                    leaves(&b.condition, &mut out);
                }
            }
            true
        });
        if windowed {
            return Vec::new();
        }
    }
    out.truncate(4);
    out
}
