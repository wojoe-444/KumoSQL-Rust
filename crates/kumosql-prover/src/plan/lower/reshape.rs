//! A reshape consumes one private relation. Only the new range joins the
//! enclosing FROM frame, even when both ranges have the same spelling.
use super::*;
use std::collections::BTreeSet;

impl ReshapeLiteral {
    fn parse(expr: &Expr) -> Result<Self> {
        match expr.unnested() {
            Expr::Literal(Literal::Null) => Ok(Self::Null),
            Expr::Literal(Literal::Bool(b)) => Ok(Self::Bool(*b)),
            Expr::Literal(Literal::String(s)) => Ok(Self::String(s.value.clone())),
            Expr::Literal(Literal::Int(n)) => {
                n.parse().map(Self::Int).map_err(|_| Barrier::Expression)
            }
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => {
                let Expr::Literal(Literal::Int(n)) = expr.unnested() else {
                    return Err(Barrier::Expression);
                };
                format!("-{n}")
                    .parse()
                    .map(Self::Int)
                    .map_err(|_| Barrier::Expression)
            }
            _ => Err(Barrier::Expression),
        }
    }

    fn pivot_name(&self, alias: Option<&Ident>, prefix: Option<&Ident>) -> String {
        let label = match (alias, self) {
            (Some(a), _) => a.value.clone(),
            (_, Self::Null) => "NULL".into(),
            (_, Self::Bool(b)) => b.to_string(),
            (_, Self::String(s)) => s.clone(),
            (_, Self::Int(i)) if *i < 0 => format!("minus_{}", i.unsigned_abs()),
            (_, Self::Int(i)) if prefix.is_none() => format!("_{i}"),
            (_, Self::Int(i)) => i.to_string(),
        };
        match prefix {
            Some(p) => format!("{}_{label}", p.value),
            None => label,
        }
    }
}

impl<'a> Plan<'a> {
    pub(super) fn reshape(
        &mut self,
        factor: &'a TableFactor,
        table: &'a TableFactor,
        ctx: &mut Context,
    ) -> Result<NodeId> {
        let scope = ctx.frame.scope;
        let blocked = self.blocked_aliases(ctx);
        let mut private = Context {
            frame: Frame {
                scope,
                ranges: vec![],
            },
            blocked: &blocked,
            ..*ctx
        };
        let input = self.base_factor(table, &mut private, true)?;
        if private.frame.open() {
            return Err(Barrier::Factor);
        }
        let columns = self.reshape_layout(&self.nodes[input.0].slots)?;
        // No correlated fallback for a missing selector or aggregate argument.
        private.outer = &[];
        let binding =
            self.bind_range(factor, factor.alias().map(|a| a.value.clone()), &ctx.frame)?;
        let (op, slots) = match factor {
            TableFactor::Pivot { .. } => self.pivot(input, binding, factor, &private)?,
            TableFactor::Unpivot { .. } => self.unpivot(input, binding, factor, &columns)?,
            _ => unreachable!(),
        };
        self.reshape_layout(&slots)?;
        ctx.frame.ranges.push(Range {
            binding,
            slots: slots.clone(),
            open: None,
            extended: false,
        });
        Ok(self.node(scope, op, slots, false))
    }

    fn reshape_layout(&self, slots: &[SlotId]) -> Result<BTreeMap<String, SlotId>> {
        let mut columns = BTreeMap::new();
        if slots.is_empty() {
            return Err(Barrier::Factor);
        }
        for &id in slots {
            let slot = &self.slots[id.0];
            let name = slot.name.as_deref().ok_or(Barrier::Unresolved)?;
            if name.is_empty() || !name.is_ascii() || !matches!(slot.ty, Type::Known(_)) {
                return Err(Barrier::Unresolved);
            }
            if columns.insert(name.to_ascii_lowercase(), id).is_some() {
                return Err(Barrier::Duplicate);
            }
        }
        Ok(columns)
    }

    fn carried(&mut self, input: NodeId, used: &BTreeSet<usize>) -> (Vec<SlotId>, Vec<SlotId>) {
        let kept: Vec<_> = self.nodes[input.0]
            .slots
            .iter()
            .copied()
            .filter(|s| !used.contains(&s.0))
            .collect();
        let outputs = kept
            .iter()
            .map(|&s| {
                self.slot(Slot {
                    origin: Lineage::Copy(s),
                    ..self.slots[s.0].clone()
                })
            })
            .collect();
        (kept, outputs)
    }

    fn pivot_read(
        &mut self,
        expr: &'a Expr,
        ctx: &Context,
        used: &mut BTreeSet<usize>,
    ) -> Result<ExprId> {
        if !matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
            return Err(Barrier::Expression);
        }
        let id = self.expr(expr, ctx)?;
        used.insert(self.direct(id).ok_or(Barrier::Expression)?.0);
        Ok(id)
    }

    fn pivot_call(
        &mut self,
        item: &'a ExprWithAlias,
        ctx: &Context,
        used: &mut BTreeSet<usize>,
    ) -> Result<PivotCall> {
        use PivotFunction::*;
        let Expr::Function(f) = &item.expr else {
            return Err(Barrier::Expression);
        };
        if f.name.0.len() != 1
            || f.over.is_some()
            || f.null_treatment.is_some()
            || f.having.is_some()
            || !f.order_by.is_empty()
            || f.limit.is_some()
            || f.no_parens
        {
            return Err(Barrier::Expression);
        }
        let function = match (f.upper_name().as_str(), f.args.as_slice()) {
            ("COUNT", [FunctionArg::Wildcard]) if !f.distinct => CountStar,
            (name, [FunctionArg::Expr(expr)]) => {
                let id = self.pivot_read(expr, ctx, used)?;
                match (name, &self.expressions[id.0].ty) {
                    ("COUNT", Type::Known(Domain::Int64 | Domain::Bool)) => Count(id),
                    ("COUNTIF", Type::Known(Domain::Bool)) => CountIf(id),
                    ("SUM", Type::Known(Domain::Int64)) => Sum(id),
                    ("MIN", Type::Known(Domain::Int64)) => Min(id),
                    ("MAX", Type::Known(Domain::Int64)) => Max(id),
                    _ => return Err(Barrier::Expression),
                }
            }
            _ => return Err(Barrier::Expression),
        };
        Ok(PivotCall {
            hazards: Hazards {
                may_error: !matches!(function, Min(_) | Max(_)),
                ..Hazards::default()
            },
            function,
            distinct: f.distinct,
        })
    }

    fn pivot(
        &mut self,
        input: NodeId,
        binding: BindingId,
        factor: &'a TableFactor,
        ctx: &Context,
    ) -> Result<(Op, Vec<SlotId>)> {
        let TableFactor::Pivot {
            aggregates,
            value_column,
            values,
            ..
        } = factor
        else {
            unreachable!()
        };
        if aggregates.is_empty()
            || values.is_empty()
            || aggregates.len().saturating_mul(values.len()) > 1024
            || (aggregates.len() > 1 && aggregates.iter().any(|a| a.alias.is_none()))
        {
            return Err(Barrier::Factor);
        }
        let mut used = BTreeSet::new();
        let selector = self.pivot_read(value_column, ctx, &mut used)?;
        let calls = aggregates
            .iter()
            .map(|a| self.pivot_call(a, ctx, &mut used))
            .collect::<Result<Vec<_>>>()?;
        let (keys, mut slots) = self.carried(input, &used);
        for key in &keys {
            scalar_domain(&self.slots[key.0].ty)?;
        }
        let domain = scalar_domain(&self.expressions[selector.0].ty)?.clone();
        if matches!(domain, Domain::Float64) {
            return Err(Barrier::Expression);
        }
        let mut buckets = Vec::new();
        for (bucket, item) in values.iter().enumerate() {
            use ReshapeLiteral::*;
            let value = ReshapeLiteral::parse(&item.expr)?;
            if !matches!(
                (&domain, &value),
                (_, Null)
                    | (Domain::Int64, Int(_))
                    | (Domain::Bool, Bool(_))
                    | (Domain::String(_), String(_))
            ) {
                return Err(Barrier::Expression);
            }
            for (aggregate, call) in calls.iter().enumerate() {
                use PivotFunction::*;
                let name =
                    value.pivot_name(item.alias.as_ref(), aggregates[aggregate].alias.as_ref());
                let nulls = match call.function {
                    CountStar | Count(_) | CountIf(_) => Nullability::NonNull,
                    Sum(_) | Min(_) | Max(_) => Nullability::MaybeNull,
                };
                slots.push(self.slot(Slot {
                    name: Some(name),
                    ty: Type::Known(Domain::Int64),
                    nulls,
                    origin: Lineage::PivotCell {
                        binding,
                        bucket,
                        aggregate,
                    },
                }));
            }
            buckets.push(value);
        }
        Ok((
            Op::Pivot {
                input,
                binding,
                keys,
                selector,
                buckets,
                aggregates: calls,
            },
            slots,
        ))
    }

    fn unpivot(
        &mut self,
        input: NodeId,
        binding: BindingId,
        factor: &TableFactor,
        layout: &BTreeMap<String, SlotId>,
    ) -> Result<(Op, Vec<SlotId>)> {
        let TableFactor::Unpivot {
            include_nulls,
            value_columns,
            name_column,
            columns,
            ..
        } = factor
        else {
            unreachable!()
        };
        let include_nulls = include_nulls.unwrap_or(false);
        if columns.is_empty() || value_columns.is_empty() {
            return Err(Barrier::Factor);
        }
        let mut used = BTreeSet::new();
        let mut entries = Vec::new();
        let mut label_domain = None;
        for item in columns {
            if item.columns.len() != value_columns.len() {
                return Err(Barrier::Factor);
            }
            let mut values = Vec::new();
            for c in &item.columns {
                let &s = layout
                    .get(&c.value.to_ascii_lowercase())
                    .ok_or(Barrier::Unresolved)?;
                used.insert(s.0);
                values.push(s);
            }
            let label = match &item.alias {
                Some(expr) => ReshapeLiteral::parse(expr)?,
                None => ReshapeLiteral::String(
                    item.columns
                        .iter()
                        .map(|c| c.value.as_str())
                        .collect::<Vec<_>>()
                        .join("_"),
                ),
            };
            let domain = match label {
                ReshapeLiteral::Int(_) => Domain::Int64,
                ReshapeLiteral::String(_) => Domain::String(None),
                _ => return Err(Barrier::Expression),
            };
            if label_domain.get_or_insert(domain.clone()) != &domain {
                return Err(Barrier::Expression);
            }
            entries.push(UnpivotEntry { values, label });
        }
        let (_, mut slots) = self.carried(input, &used);
        for (i, name) in value_columns.iter().enumerate() {
            let ty = self.slots[entries[0].values[i].0].ty.clone();
            scalar_domain(&ty)?;
            if entries.iter().any(|e| self.slots[e.values[i].0].ty != ty) {
                return Err(Barrier::Expression);
            }
            // A surviving tuple may still have NULL in any one position.
            let non_null = (!include_nulls && value_columns.len() == 1)
                || entries
                    .iter()
                    .all(|e| self.slots[e.values[i].0].nulls == Nullability::NonNull);
            slots.push(self.slot(Slot {
                name: Some(name.value.clone()),
                ty,
                nulls: if non_null {
                    Nullability::NonNull
                } else {
                    Nullability::MaybeNull
                },
                origin: Lineage::UnpivotValue(binding, i),
            }));
        }
        slots.push(self.slot(Slot {
            name: Some(name_column.value.clone()),
            ty: Type::Known(label_domain.ok_or(Barrier::Factor)?),
            nulls: Nullability::NonNull,
            origin: Lineage::UnpivotLabel(binding),
        }));
        Ok((
            Op::Unpivot {
                input,
                binding,
                entries,
                include_nulls,
            },
            slots,
        ))
    }
}

fn scalar_domain(ty: &Type) -> Result<&Domain> {
    match ty {
        Type::Known(domain @ (Domain::Int64 | Domain::Bool | Domain::Float64)) => Ok(domain),
        Type::Known(domain @ Domain::String(Some(spec))) if spec.is_empty() => Ok(domain),
        Type::Known(Domain::String(_)) => Err(Barrier::Collation),
        _ => Err(Barrier::Expression),
    }
}
