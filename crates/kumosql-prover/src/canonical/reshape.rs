//! Reshapes have a private input binding. Only the result is a FROM sibling,
//! and neither keys nor NOT NULL facts carry through to that result.

use super::*;

impl Canon<'_> {
    pub(super) fn resolve_reshape(&mut self, factor: &mut TableFactor) -> CResult<()> {
        let (TableFactor::Pivot { table, .. } | TableFactor::Unpivot { table, .. }) = factor else {
            unreachable!()
        };
        let outer = std::mem::take(self.top());
        self.resolve_factor(table)?;
        let [input] = self.top().sources.as_slice() else {
            return unsupported("a reshape over multiple input bindings");
        };
        let mut input = input.clone();
        // A by-name set operation can expose columns from the right operand.
        // Never derive an implicit grouping layout just from its left side.
        match &**table {
            TableFactor::Table { .. } => {}
            TableFactor::Derived { subquery, .. }
                if matches!(&subquery.body,
                SetExpr::Select(s) if s.select_as.is_none()) =>
            {
                if let Some(mut base) = passthrough_table(subquery) {
                    let base_alias = &base.alias().expect("resolved table").value;
                    if let Some((_, schema)) = self.table_of(base_alias) {
                        input.columns =
                            (!schema.columns.is_empty()).then(|| schema.columns.clone());
                    }
                    self.aliases
                        .insert(input.alias.clone(), self.aliases[base_alias].clone());
                    base.set_alias(Some(Ident::new(&input.alias)));
                    **table = base;
                    self.step("identity SELECT * removed from reshape input");
                }
            }
            _ => input.columns = None,
        }
        self.top().sources[0].columns.clone_from(&input.columns);
        match factor {
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                alias,
            } => {
                for expr in std::iter::once(value_column.as_mut())
                    .chain(aggregates.iter_mut().map(|a| &mut a.expr))
                {
                    if crate::util::contains_subquery(expr) || contains_window(expr) {
                        return unsupported("a subquery or window inside PIVOT");
                    }
                    self.resolve_expr(expr)?;
                    // Folding away even one column read can add an implicit grouping key.
                    let normalized = self.norm_expr(expr.clone())?;
                    if reads(expr) == reads(&normalized) {
                        *expr = normalized;
                    }
                }
                if values.iter().any(|v| !matches!(v.expr, Expr::Literal(_))) {
                    return unsupported("a non-literal PIVOT value");
                }
                *self.top() = outer;
                if let Some(mut select) =
                    conditional_projection(&input, aggregates, value_column, values)
                {
                    if let Some((key, _)) = self.table_of(&input.alias) {
                        self.assume(format!("{key} has exactly its declared columns (declared)"));
                    }
                    select.from.push(TableWithJoins {
                        relation: (**table).clone(),
                        joins: vec![],
                    });
                    let query = Query::from_select(select);
                    self.bind_derived(alias, output_columns(&query));
                    *factor = TableFactor::Derived {
                        subquery: Box::new(query),
                        alias: alias.take(),
                        sample: None,
                    };
                    self.step(
                        "PIVOT to conditional aggregates over every implicit grouping column",
                    );
                } else {
                    self.bind_derived(alias, None);
                    self.step("PIVOT compared structurally");
                }
            }
            TableFactor::Unpivot {
                include_nulls,
                columns,
                value_columns,
                name_column,
                alias,
                ..
            } => {
                *self.top() = outer;
                // Labels are data, including the spelling of implicit labels. Keep
                // each tuple intact and in order, even when labels or reads repeat.
                if columns.iter().any(|c| {
                    c.columns.len() != value_columns.len()
                        || !matches!(
                            c.alias,
                            None | Some(Expr::Literal(Literal::String(_) | Literal::Int(_)))
                        )
                }) {
                    return unsupported("UNPIVOT tuple width or label");
                }
                include_nulls.get_or_insert(false);
                let names = input.columns.map(|mut names| {
                    names.retain(|name| {
                        !columns
                            .iter()
                            .flat_map(|c| &c.columns)
                            .any(|c| c.matches(name))
                    });
                    names.extend(value_columns.iter().map(|id| id.value.to_lowercase()));
                    names.push(name_column.value.to_lowercase());
                    names
                });
                self.bind_derived(alias, names);
                self.step("UNPIVOT compared structurally (default EXCLUDE NULLS)");
            }
            _ => unreachable!(),
        }
        Ok(())
    }
}

/// The caller has just resolved a lone PIVOT. Selecting a subset or renaming
/// columns can change its projection, but never its grouping list.
pub(super) fn project_pivot(outer: &Select) -> Option<Select> {
    if outer.distinct
        || outer.select_as.is_some()
        || outer.group_by.is_some()
        || outer.where_clause.is_some()
        || outer.having.is_some()
        || outer.qualify.is_some()
    {
        return None;
    }
    let TableFactor::Derived {
        subquery,
        alias: Some(alias),
        ..
    } = &outer.from[0].relation
    else {
        return None;
    };
    let SetExpr::Select(inner) = &subquery.body else {
        return None;
    };
    let mut projection = Vec::new();
    for item in &outer.projection {
        let SelectItem::Expr {
            expr: Expr::CompoundIdentifier(path),
            alias: output,
        } = item
        else {
            return None;
        };
        let [source, name] = path.as_slice() else {
            return None;
        };
        if source != alias {
            return None;
        }
        let expr = inner.projection.iter().find_map(|i| match i {
            SelectItem::Expr {
                expr,
                alias: Some(a),
            } if a == name => Some(expr.clone()),
            _ => None,
        })?;
        projection.push(SelectItem::Expr {
            expr,
            alias: output.clone(),
        });
    }
    Some(Select {
        projection,
        ..(**inner).clone()
    })
}

fn passthrough_table(query: &Query) -> Option<TableFactor> {
    let s = mergeable(query)?;
    let [from] = s.from.as_slice() else {
        return None;
    };
    let [SelectItem::Wildcard(options)] = s.projection.as_slice() else {
        return None;
    };
    (s.where_clause.is_none()
        && options.except.is_empty()
        && options.replace.is_empty()
        && matches!(
            from.relation,
            TableFactor::Table {
                system_time: None,
                sample: None,
                ..
            }
        ))
    .then(|| from.relation.clone())
}

fn reads(expr: &Expr) -> HashSet<Vec<String>> {
    #[derive(Default)]
    struct Reads(HashSet<Vec<String>>);
    impl Visitor for Reads {
        fn visit_expr(&mut self, expr: &Expr) {
            if let Some(parts) = column_parts(expr) {
                self.0.insert(parts);
            }
        }
    }
    let mut reads = Reads::default();
    walk_expr(expr, &mut reads);
    reads.0
}

/// Keep the input bag unfiltered. A missing bucket still contributes a NULL
/// (zero for counts), and an empty global aggregate still returns one row.
fn conditional_projection(
    input: &Source,
    aggregates: &[ExprWithAlias],
    key: &Expr,
    values: &[ExprWithAlias],
) -> Option<Select> {
    let columns = input.columns.as_ref()?;
    let mut names = HashSet::new();
    if columns.is_empty()
        || !columns.iter().all(|c| !c.is_empty() && names.insert(c))
        || aggregates.is_empty()
        || values.is_empty()
        || aggregates.len().saturating_mul(values.len()) > 1024
    {
        return None;
    }
    let mut used = HashSet::new();
    let mut consume = |expr: &Expr| {
        let Expr::CompoundIdentifier(path) = expr else {
            return None;
        };
        let [alias, col] = path.as_slice() else {
            return None;
        };
        if alias.value != input.alias || !names.contains(&col.value) {
            return None;
        }
        used.insert(col.value.clone());
        Some(())
    };
    consume(key)?;
    let mut calls = Vec::new();
    for agg in aggregates {
        let Expr::Function(f) = &agg.expr else {
            return None;
        };
        if f.over.is_some()
            || f.null_treatment.is_some()
            || f.limit.is_some()
            || !f.order_by.is_empty()
            || f.having.is_some()
            || f.name.0.len() != 1
            || (aggregates.len() > 1 && agg.alias.is_none())
        {
            return None;
        }
        match (f.upper_name().as_str(), f.args.as_slice()) {
            ("COUNT", [FunctionArg::Wildcard]) if !f.distinct => (),
            ("SUM" | "AVG" | "MIN" | "MAX" | "COUNT" | "COUNTIF", [FunctionArg::Expr(e)]) => {
                consume(e)?
            }
            _ => return None,
        }
        calls.push((f.as_ref(), agg.alias.as_ref()));
    }

    let mut select = Select::new(vec![]);
    let mut groups = Vec::new();
    let mut outputs = HashSet::new();
    for col in columns.iter().filter(|c| !used.contains(*c)) {
        let expr = compound(&input.alias, col);
        groups.push(GroupByItem::Expr(expr.clone()));
        outputs.insert(col.clone());
        select.projection.push(SelectItem::Expr {
            expr,
            alias: Some(Ident::new(col.clone())),
        });
    }
    if !groups.is_empty() {
        select.group_by = Some(GroupBy::Items(groups));
    }
    // Do not mix literal domains: a common IN-list coercion can differ
    // from individual comparisons. NULL is a bucket, never an equality.
    let mut domain = None;
    for value in values {
        let Expr::Literal(lit) = &value.expr else {
            return None;
        };
        let condition = if matches!(lit, Literal::Null) {
            Expr::IsNull {
                expr: Box::new(key.clone()),
                negated: false,
            }
        } else {
            let kind = std::mem::discriminant(lit);
            if !matches!(lit, Literal::String(_) | Literal::Int(_) | Literal::Bool(_))
                || domain.replace(kind).is_some_and(|prev| prev != kind)
            {
                return None;
            }
            Expr::binary(key.clone(), BinaryOperator::Eq, value.expr.clone())
        };
        for &(f, prefix) in &calls {
            let name = pivot_name(value, prefix)?;
            if !outputs.insert(name.clone()) {
                return None;
            }
            let function = match &f.args[0] {
                FunctionArg::Wildcard => Function::new("COUNTIF", vec![condition.clone()]),
                FunctionArg::Expr(e) => {
                    let mut call = f.clone();
                    call.args = vec![FunctionArg::Expr(Expr::Case {
                        operand: None,
                        branches: vec![CaseWhen {
                            condition: condition.clone(),
                            result: e.clone(),
                        }],
                        else_result: None,
                    })];
                    call
                }
                _ => return None,
            };
            select.projection.push(SelectItem::Expr {
                expr: Expr::Function(Box::new(function)),
                alias: Some(Ident::new(name)),
            });
        }
    }
    Some(select)
}

fn pivot_name(value: &ExprWithAlias, prefix: Option<&Ident>) -> Option<String> {
    let label = match (&value.alias, &value.expr) {
        (Some(a), _) => a.value.clone(),
        (_, Expr::Literal(Literal::Null)) => "null".into(),
        (_, Expr::Literal(Literal::Bool(b))) => b.to_string(),
        (_, Expr::Literal(Literal::String(s))) => s.value.clone(),
        (_, Expr::Literal(Literal::Int(n))) => {
            let n = n.parse::<u64>().ok()?;
            if prefix.is_some() {
                n.to_string()
            } else {
                format!("_{n}")
            }
        }
        _ => return None,
    };
    let name = match prefix {
        Some(p) => format!("{}_{label}", p.value),
        None => label,
    };
    (name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then(|| name.to_ascii_lowercase())
}
