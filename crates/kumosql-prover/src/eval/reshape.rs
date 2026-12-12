//! PIVOT and UNPIVOT operate on their own input scope. Only the resulting
//! columns (and the reshaped table's alias) are visible to the enclosing SELECT.
use super::*;
use std::collections::HashSet;

pub(super) fn output(rel: Relation, alias: &Option<Ident>, offset: usize) -> R<FromRows> {
    let mut seen = HashSet::new();
    if rel.columns.iter().any(|c| !seen.insert(c)) {
        return unsupported("repeated reshape output names");
    }
    Ok((
        vec![Src {
            alias: alias.as_ref().map(|a| lower(&a.value)),
            columns: rel.columns,
            offset,
        }],
        rel.rows,
        Vec::new(),
    ))
}

fn keep_columns(sources: &[Src], used: &HashSet<usize>) -> (Vec<usize>, Vec<String>) {
    (0..width(sources))
        .filter(|i| !used.contains(i))
        .map(|i| (i, column_name(sources, i)))
        .unzip()
}

fn pivot_name(value: &Value, alias: &Option<Ident>, aggregate: &Option<Ident>) -> R<String> {
    let name = if let Some(a) = alias {
        lower(&a.value)
    } else {
        match value {
            Value::Null => "null".into(),
            Value::Str(s) => lower(s),
            Value::Bool(b) => b.to_string(),
            Value::Int(i) if *i < 0 => format!("minus_{}", i.unsigned_abs()),
            Value::Int(i) if aggregate.is_none() => format!("_{i}"),
            Value::Int(i) => i.to_string(),
            _ => return unsupported("PIVOT literal needs an explicit alias"),
        }
    };
    Ok(match aggregate {
        Some(a) => format!("{}_{name}", lower(&a.value)),
        None => name,
    })
}

impl Evaluator<'_> {
    fn mark_columns(&self, e: &Expr, sources: &[Src], used: &mut HashSet<usize>) -> R<()> {
        if let Some(parts) = crate::util::column_parts(e) {
            let Some(i) = self.column_index(&parts, sources, &[])? else {
                return unsupported("PIVOT reference outside its input");
            };
            used.insert(i);
        } else if matches!(
            e,
            Expr::Subquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } | Expr::ArraySubquery(_)
        ) {
            return unsupported("subquery in PIVOT");
        } else {
            for child in crate::util::children(e) {
                self.mark_columns(child, sources, used)?;
            }
        }
        Ok(())
    }

    pub(super) fn pivot(
        &self,
        (sources, rows, using): FromRows,
        aggregates: &[ExprWithAlias],
        key: &Expr,
        values: &[ExprWithAlias],
    ) -> R<Relation> {
        if !using.is_empty() || aggregates.is_empty() || values.is_empty() {
            return unsupported("PIVOT on USING or with an empty list");
        }
        let mut used = HashSet::new();
        self.mark_columns(key, &sources, &mut used)?;
        let mut funcs = Vec::new();
        for item in aggregates {
            let Expr::Function(f) = item.expr.unnested() else {
                return unsupported("PIVOT requires aggregate calls");
            };
            if !is_aggregate_call(f) || (aggregates.len() > 1 && item.alias.is_none()) {
                return unsupported("PIVOT aggregate or alias");
            }
            self.mark_columns(&item.expr, &sources, &mut used)?;
            funcs.push(f);
        }
        let (keep, mut columns) = keep_columns(&sources, &used);
        let mut targets = Vec::new();
        for item in values {
            let v = self.reshape_literal(&item.expr)?;
            self.spend(aggregates.len())?;
            for agg in aggregates {
                columns.push(pivot_name(&v, &item.alias, &agg.alias)?);
            }
            targets.push(v);
        }

        // Keep groups even if none of their keys match. A global aggregate
        // also has one group on empty input.
        let mut groups = IndexMap::new();
        let empty = || vec![Vec::new(); targets.len()];
        if keep.is_empty() {
            groups.insert(String::new(), (Vec::new(), empty()));
        }
        let mut env = vec![Frame {
            sources: Rc::new(sources),
            using: Rc::new(using),
            row: Rc::new(Vec::new()),
            group: None,
        }];
        for row in rows {
            self.spend(keep.len() + targets.len())?;
            let head: Vec<_> = keep.iter().map(|&i| row[i].clone()).collect();
            let (_, buckets) = groups
                .entry(row_key(&head))
                .or_insert_with(|| (head, empty()));
            env[0].row = Rc::new(row);
            let actual = self.eval(key, &env)?;
            for (target, bucket) in targets.iter().zip(buckets) {
                let hit = match (&actual, target) {
                    (Value::Null, Value::Null) => true,
                    (Value::Null, _) | (_, Value::Null) => false,
                    _ => compare(&actual, target)?.is_eq(),
                };
                if hit {
                    bucket.push(env[0].row.clone());
                }
            }
        }
        let mut rows = Vec::new();
        for (mut head, buckets) in groups.into_values() {
            self.spend(columns.len())?;
            for bucket in buckets {
                for f in &funcs {
                    head.push(self.aggregate(f, &bucket, &env)?);
                }
            }
            rows.push(head);
        }
        Ok(Relation { columns, rows })
    }

    fn reshape_literal(&self, e: &Expr) -> R<Value> {
        match e.unnested() {
            Expr::Literal(_) => self.eval(e, &Vec::new()),
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } if matches!(expr.unnested(), Expr::Literal(Literal::Int(_))) => {
                self.eval(e, &Vec::new())
            }
            _ => unsupported("nonliteral reshape label"),
        }
    }

    pub(super) fn unpivot(
        &self,
        (sources, input, using): FromRows,
        include_nulls: bool,
        value_columns: &[Ident],
        name_column: &Ident,
        items: &[UnpivotColumns],
    ) -> R<Relation> {
        if !using.is_empty() || value_columns.is_empty() || items.is_empty() {
            return unsupported("UNPIVOT on USING or with an empty list");
        }
        let mut used = HashSet::new();
        let mut entries = Vec::new();
        let mut label_type = None;
        for item in items {
            if item.columns.len() != value_columns.len() {
                return unsupported("UNPIVOT column count");
            }
            let mut indices = Vec::new();
            for c in &item.columns {
                let i = unique_column(&sources, &lower(&c.value))?;
                used.insert(i);
                indices.push(i);
            }
            let label = match &item.alias {
                Some(e) => self.reshape_literal(e)?,
                None => Value::Str(
                    item.columns
                        .iter()
                        .map(|c| c.value.as_str())
                        .collect::<Vec<_>>()
                        .join("_"),
                ),
            };
            if !matches!(label, Value::Str(_) | Value::Int(_))
                || label_type.is_some_and(|t| t != label.type_name())
            {
                return unsupported("UNPIVOT requires uniform string or integer labels");
            }
            label_type = Some(label.type_name());
            entries.push((indices, label));
        }
        let (keep, mut columns) = keep_columns(&sources, &used);
        columns.extend(value_columns.iter().map(|c| lower(&c.value)));
        columns.push(lower(&name_column.value));
        let mut rows = Vec::new();
        let mut types = vec![None; value_columns.len()];
        for row in input {
            for (indices, label) in &entries {
                self.spend(columns.len())?;
                for (ty, &idx) in types.iter_mut().zip(indices) {
                    let v = &row[idx];
                    if !v.is_null()
                        && ty
                            .replace(v.type_name())
                            .is_some_and(|old| old != v.type_name())
                    {
                        return unsupported("UNPIVOT columns with different types");
                    }
                }
                if !include_nulls && indices.iter().all(|&i| row[i].is_null()) {
                    continue;
                }
                let mut out: Vec<_> = keep
                    .iter()
                    .chain(indices)
                    .map(|&i| row[i].clone())
                    .collect();
                out.push(label.clone());
                rows.push(out);
            }
        }
        Ok(Relation { columns, rows })
    }
}
