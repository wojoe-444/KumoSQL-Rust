use super::*;

mod reshape;

type Definitions = BTreeMap<String, NodeId>;

struct Range {
    binding: BindingId,
    slots: Vec<SlotId>,
    open: Option<Source>,
    extended: bool,
}

struct Frame {
    scope: ScopeId,
    ranges: Vec<Range>,
}

impl Frame {
    fn slots(&self) -> Vec<SlotId> {
        self.ranges
            .iter()
            .flat_map(|r| r.slots.iter().copied())
            .collect()
    }

    fn open(&self) -> bool {
        self.ranges.iter().any(|r| r.open.is_some())
    }
}

struct Context<'c> {
    catalog: &'c Catalog,
    definitions: &'c Definitions,
    frame: Frame,
    outer: &'c [&'c Frame],
    // Aliases of FROM siblings, at this or an enclosing level, whose columns a derived
    // table cannot reference. A path starting with one may be an implicit UNNEST.
    blocked: &'c [String],
}

impl<'a> Plan<'a> {
    pub(crate) fn lower(query: &'a Query, catalog: &Catalog) -> Result<(Self, NodeId)> {
        let mut plan = Self::default();
        let root = plan.query(query, catalog, &BTreeMap::new(), &[], &[])?;
        Ok((plan, root))
    }

    fn query(
        &mut self,
        query: &'a Query,
        catalog: &Catalog,
        inherited: &Definitions,
        outer: &[&Frame],
        blocked: &[String],
    ) -> Result<NodeId> {
        let scope = ScopeId(self.scopes.len());
        self.scopes.push(Scope {
            query,
            correlated_parent: outer.first().map(|f| f.scope),
        });
        if !query.order_by.is_empty() || query.limit.is_some() {
            return Err(Barrier::SortOrLimit);
        }
        if query.is_pipe() {
            return Err(Barrier::SetOrPipe);
        }
        let mut definitions = inherited.clone();
        if let Some(with) = &query.with {
            if with.recursive {
                return Err(Barrier::Recursive);
            }
            let mut names = std::collections::BTreeSet::new();
            for cte in &with.ctes {
                let name = cte.name.value.to_ascii_lowercase();
                if !names.insert(name.clone()) {
                    return Err(Barrier::Duplicate);
                }
                let definition = self.query(&cte.query, catalog, &definitions, &[], &[])?;
                definitions.insert(name, definition);
            }
        }
        let SetExpr::Select(select) = &query.body else {
            return Err(Barrier::SetOrPipe);
        };
        if select.qualify.is_some() || !select.window.is_empty() {
            return Err(Barrier::Window);
        }
        if select.select_as.is_some() || select.having.is_some() {
            return Err(Barrier::SelectShape);
        }

        let mut ctx = Context {
            catalog,
            definitions: &definitions,
            frame: Frame {
                scope,
                ranges: vec![],
            },
            outer,
            blocked,
        };
        let mut input = if let Some((first, rest)) = select.from.split_first() {
            let mut input = self.lower_from(first, &mut ctx)?;
            for from in rest {
                if !from.joins.is_empty() || !matches!(from.relation, TableFactor::Unnest { .. }) {
                    return Err(Barrier::Join);
                }
                input = self.unnest(input, &from.relation, JoinKind::Cross, None, &mut ctx)?;
            }
            input
        } else {
            self.node(scope, Op::Unit, vec![], false)
        };
        if let Some(predicate) = &select.where_clause {
            let filter = self.expr(predicate, &ctx)?;
            input = self.node(
                scope,
                Op::Filter(input, filter),
                ctx.frame.slots(),
                ctx.frame.open(),
            );
        }
        let mut outputs = vec![];
        for item in &select.projection {
            match item {
                SelectItem::Expr { expr, .. } => {
                    outputs.push((item.output_name(), self.expr(expr, &ctx)?))
                }
                SelectItem::Wildcard(options) => {
                    self.star(item, options, &ctx.frame.ranges, scope, &mut outputs)?
                }
                SelectItem::QualifiedWildcard {
                    qualifier: Expr::Identifier(name),
                    options,
                } => {
                    let range = ctx
                        .frame
                        .ranges
                        .iter()
                        .find(|r| {
                            self.bindings[r.binding.0]
                                .alias
                                .as_deref()
                                .is_some_and(|a| name.matches(a))
                        })
                        .ok_or(Barrier::Unresolved)?;
                    if matches!(
                        self.bindings[range.binding.0].factor,
                        TableFactor::Unnest { .. }
                    ) {
                        return Err(Barrier::StarModifier);
                    }
                    self.star(
                        item,
                        options,
                        std::slice::from_ref(range),
                        scope,
                        &mut outputs,
                    )?;
                }
                _ => return Err(Barrier::StarModifier),
            }
        }
        let grouping = self.grouping(select.group_by.as_ref(), &outputs, &ctx)?;
        let op = match grouping {
            Some(keys) => Op::Group(input, keys),
            None => Op::Project(input),
        };
        let slots = outputs
            .into_iter()
            .map(|(name, id)| {
                let e = &self.expressions[id.0];
                self.slot(Slot {
                    name,
                    ty: e.ty.clone(),
                    nulls: e.nulls,
                    origin: Lineage::Output(id),
                })
            })
            .collect();
        let output = self.node(scope, op, slots, false);
        Ok(if select.distinct {
            self.node(
                scope,
                Op::Distinct(output),
                self.nodes[output.0].slots.clone(),
                false,
            )
        } else {
            output
        })
    }

    fn lower_from(&mut self, from: &'a TableWithJoins, ctx: &mut Context) -> Result<NodeId> {
        let scope = ctx.frame.scope;
        let mut left = if matches!(from.relation, TableFactor::Unnest { .. }) {
            let unit = self.node(scope, Op::Unit, vec![], false);
            self.unnest(unit, &from.relation, JoinKind::Cross, None, ctx)?
        } else {
            self.factor(&from.relation, ctx)?
        };
        for join in &from.joins {
            if !join.natural && matches!(join.relation, TableFactor::Unnest { .. }) {
                let on = match (&join.constraint, join.kind) {
                    (JoinConstraint::On(e), JoinKind::Inner | JoinKind::Left) => Some(e),
                    (JoinConstraint::None, JoinKind::Cross | JoinKind::Inner | JoinKind::Left) => {
                        None
                    }
                    _ => return Err(Barrier::Join),
                };
                left = self.unnest(left, &join.relation, join.kind, on, ctx)?;
                continue;
            }
            let JoinConstraint::On(predicate) = &join.constraint else {
                return Err(Barrier::Join);
            };
            if join.natural || join.kind == JoinKind::Cross {
                return Err(Barrier::Join);
            }
            let right = self.factor(&join.relation, ctx)?;
            // Evaluate ON before creating any null-supplied output slots.
            let on = self.expr(predicate, ctx)?;
            let last = ctx.frame.ranges.len() - 1;
            for (i, range) in ctx.frame.ranges.iter_mut().enumerate() {
                if matches!(
                    (join.kind, i == last),
                    (JoinKind::Left, true) | (JoinKind::Right, false) | (JoinKind::Full, _)
                ) {
                    range.extended = true;
                    for id in &mut range.slots {
                        *id = self.slot(Slot {
                            nulls: Nullability::Extended,
                            origin: Lineage::Copy(*id),
                            ..self.slots[id.0].clone()
                        });
                    }
                }
            }
            left = self.node(
                scope,
                Op::Join {
                    left,
                    right,
                    kind: join.kind,
                    on,
                },
                ctx.frame.slots(),
                ctx.frame.open(),
            );
        }
        Ok(left)
    }

    fn unnest(
        &mut self,
        input: NodeId,
        factor: &'a TableFactor,
        kind: JoinKind,
        predicate: Option<&'a Expr>,
        ctx: &mut Context,
    ) -> Result<NodeId> {
        let TableFactor::Unnest {
            array,
            alias: Some(alias),
            with_offset,
        } = factor
        else {
            return Err(Barrier::Factor);
        };
        let scope = ctx.frame.scope;
        let array = self.expr(array, ctx)?;
        let Type::Known(Domain::Array(inner)) = &self.expressions[array.0].ty else {
            return Err(Barrier::Factor);
        };
        let ty = Type::Known((**inner).clone());
        let offset_name = with_offset
            .as_ref()
            .map(|id| id.as_ref().map_or("offset", |n| n.value.as_str()));
        if offset_name.is_some_and(|n| alias.matches(n))
            || ctx.frame.ranges.iter().any(|r| {
                self.bindings[r.binding.0]
                    .alias
                    .as_deref()
                    .is_some_and(|other| {
                        alias.matches(other)
                            || offset_name.is_some_and(|n| other.eq_ignore_ascii_case(n))
                    })
            })
        {
            return Err(Barrier::Duplicate);
        }
        let binding = BindingId(self.bindings.len());
        self.bindings.push(Binding {
            scope,
            alias: Some(alias.value.clone()),
            factor,
        });
        let element = self.slot(Slot {
            name: Some(alias.value.clone()),
            ty,
            nulls: Nullability::MaybeNull,
            origin: Lineage::Element(binding),
        });
        let offset = offset_name.map(|name| {
            self.slot(Slot {
                name: Some(name.into()),
                ty: Type::Known(Domain::Int64),
                nulls: Nullability::NonNull,
                origin: Lineage::Offset(binding),
            })
        });
        ctx.frame.ranges.push(Range {
            binding,
            slots: std::iter::once(element).chain(offset).collect(),
            open: None,
            extended: false,
        });
        let on = predicate.map(|e| self.expr(e, ctx)).transpose()?;
        if kind == JoinKind::Left {
            let range = ctx.frame.ranges.last_mut().expect("element range");
            range.extended = true;
            for id in &mut range.slots {
                *id = self.slot(Slot {
                    nulls: Nullability::Extended,
                    origin: Lineage::Copy(*id),
                    ..self.slots[id.0].clone()
                });
            }
        }
        Ok(self.node(
            scope,
            Op::Unnest {
                input,
                array,
                binding,
                element,
                offset,
                kind,
                on,
            },
            ctx.frame.slots(),
            ctx.frame.open(),
        ))
    }

    fn factor(&mut self, factor: &'a TableFactor, ctx: &mut Context) -> Result<NodeId> {
        match factor {
            TableFactor::Pivot { table, .. } | TableFactor::Unpivot { table, .. } => {
                self.reshape(factor, table, ctx)
            }
            _ => self.base_factor(factor, ctx, false),
        }
    }

    fn bind_range(
        &mut self,
        factor: &'a TableFactor,
        alias: Option<String>,
        frame: &Frame,
    ) -> Result<BindingId> {
        if alias.as_deref().is_some_and(|name| {
            frame.ranges.iter().any(|r| {
                self.bindings[r.binding.0]
                    .alias
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(name))
            })
        }) {
            return Err(Barrier::Duplicate);
        }
        let binding = BindingId(self.bindings.len());
        self.bindings.push(Binding {
            scope: frame.scope,
            alias,
            factor,
        });
        Ok(binding)
    }

    fn blocked_aliases(&self, ctx: &Context) -> Vec<String> {
        ctx.blocked
            .iter()
            .cloned()
            .chain(
                ctx.frame
                    .ranges
                    .iter()
                    .filter_map(|r| self.bindings[r.binding.0].alias.clone()),
            )
            .collect()
    }

    fn base_factor(
        &mut self,
        factor: &'a TableFactor,
        ctx: &mut Context,
        allow_anonymous: bool,
    ) -> Result<NodeId> {
        let scope = ctx.frame.scope;
        let (alias, target) = match factor {
            TableFactor::Derived {
                subquery,
                alias,
                sample: None,
            } if allow_anonymous || alias.is_some() => (alias.as_ref().map(|a| a.value.clone()), {
                // A derived table sees enclosing expression-subquery scopes, never its
                // own FROM siblings. Paths through a sibling are declined, not guessed.
                let blocked = self.blocked_aliases(ctx);
                Ok(self.query(subquery, ctx.catalog, ctx.definitions, ctx.outer, &blocked)?)
            }),
            TableFactor::Table {
                name,
                alias,
                system_time: None,
                sample: None,
            } => {
                let parts = name.parts();
                if !(1..=3).contains(&parts.len())
                    || name
                        .0
                        .iter()
                        .any(|id| id.value.split('.').any(str::is_empty))
                    || name.base_name().contains('*')
                {
                    return Err(Barrier::Factor);
                }
                // A path starting in a visible range may be implicit UNNEST.
                if parts.len() > 1
                    && ctx
                        .frame
                        .ranges
                        .iter()
                        .chain(ctx.outer.iter().flat_map(|f| &f.ranges))
                        .any(|r| {
                            self.bindings[r.binding.0]
                                .alias
                                .as_deref()
                                .is_some_and(|a| a.eq_ignore_ascii_case(&parts[0]))
                        })
                    || ctx
                        .blocked
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(&parts[0]))
                {
                    return Err(Barrier::Factor);
                }
                let cte = if parts.len() == 1 {
                    ctx.definitions.get(&parts[0].to_ascii_lowercase()).copied()
                } else {
                    None
                };
                (
                    Some(
                        alias
                            .as_ref()
                            .map_or_else(|| name.base_name(), |a| a.value.clone()),
                    ),
                    cte.ok_or_else(|| Source {
                        environment: ctx.catalog.environment.clone(),
                        table: name.table_name(),
                    }),
                )
            }
            _ => return Err(Barrier::Factor),
        };
        let binding = self.bind_range(factor, alias, &ctx.frame)?;
        let mut open = None;
        let (op, slots) = match target {
            Ok(definition) => {
                let slots = self.nodes[definition.0]
                    .slots
                    .clone()
                    .into_iter()
                    .map(|id| {
                        self.slot(Slot {
                            origin: Lineage::Copy(id),
                            ..self.slots[id.0].clone()
                        })
                    })
                    .collect::<Vec<_>>();
                (
                    Op::Read {
                        binding,
                        definition,
                    },
                    slots,
                )
            }
            Err(source) => {
                let mut slots = vec![];
                if let Some(columns) = ctx.catalog.tables.get(&source) {
                    for (name, domain) in columns {
                        let ty = domain.clone().map(Type::Known).unwrap_or_else(|| {
                            Type::Column(source.clone(), name.to_ascii_lowercase())
                        });
                        slots.push(self.slot(Slot {
                            name: Some(name.clone()),
                            ty,
                            nulls: Nullability::MaybeNull,
                            origin: Lineage::Base(binding),
                        }));
                    }
                } else {
                    open = Some(source.clone());
                }
                (Op::Scan(binding, source), slots)
            }
        };
        let node = self.node(scope, op, slots.clone(), open.is_some());
        ctx.frame.ranges.push(Range {
            binding,
            slots,
            open,
            extended: false,
        });
        Ok(node)
    }

    fn star(
        &mut self,
        item: &'a SelectItem,
        options: &WildcardOptions,
        ranges: &[Range],
        scope: ScopeId,
        out: &mut Vec<(Option<String>, ExprId)>,
    ) -> Result<()> {
        if !options.except.is_empty() || !options.replace.is_empty() {
            return Err(Barrier::StarModifier);
        }
        if ranges.is_empty() || ranges.iter().any(|r| r.open.is_some()) {
            return Err(Barrier::OpenStar);
        }
        let start = out.len();
        for r in ranges {
            for &slot in &r.slots {
                let name = self.slots[slot.0].name.clone();
                let id = self.reference(
                    scope,
                    Origin::Star(item, out.len() - start),
                    r.binding,
                    slot,
                    0,
                );
                out.push((name, id));
            }
        }
        Ok(())
    }

    fn grouping(
        &mut self,
        group: Option<&'a GroupBy>,
        outputs: &[(Option<String>, ExprId)],
        ctx: &Context,
    ) -> Result<Option<Grouping>> {
        let Some(group) = group else {
            return Ok(outputs
                .iter()
                .any(|(_, id)| self.contains_count(*id))
                .then_some(Grouping::Global));
        };
        let GroupBy::Items(items) = group else {
            return Err(Barrier::Grouping);
        };
        if items.is_empty() {
            return Err(Barrier::Grouping);
        }
        let mut keys = vec![];
        for item in items {
            let GroupByItem::Expr(expr) = item else {
                return Err(Barrier::Grouping);
            };
            let selected = match expr {
                Expr::Literal(Literal::Int(n)) => {
                    let i = n
                        .parse::<usize>()
                        .ok()
                        .and_then(|n| n.checked_sub(1))
                        .ok_or(Barrier::Grouping)?;
                    Some(outputs.get(i).ok_or(Barrier::Grouping)?.1)
                }
                Expr::Identifier(name) => {
                    let mut matches = outputs
                        .iter()
                        .filter(|(label, _)| label.as_ref().is_some_and(|s| name.matches(s)));
                    let first = matches.next();
                    if matches.next().is_some() {
                        return Err(Barrier::Ambiguous);
                    }
                    first.map(|(_, id)| *id)
                }
                _ => None,
            };
            // Even an ordinal or an alias is a separate syntax occurrence.
            // This fragment permits only direct references as grouping keys.
            let key = if let Some(id) = selected {
                let Scalar::Ref {
                    binding,
                    slot,
                    depth: 0,
                } = self.expressions[id.0].kind
                else {
                    return Err(Barrier::Grouping);
                };
                self.reference(ctx.frame.scope, Origin::Syntax(expr), binding, slot, 0)
            } else {
                self.expr(expr, ctx)?
            };
            if !matches!(self.expressions[key.0].kind, Scalar::Ref { depth: 0, .. }) {
                return Err(Barrier::Grouping);
            }
            keys.push(key);
        }
        Ok(Some(Grouping::Keys(keys)))
    }

    fn contains_count(&self, id: ExprId) -> bool {
        match self.expressions[id.0].kind {
            Scalar::CountStar => true,
            Scalar::Nested(i) | Scalar::Cast(i, _) => self.contains_count(i),
            Scalar::Binary(l, _, r, _) => self.contains_count(l) || self.contains_count(r),
            Scalar::Array(ref values) => values.iter().any(|&id| self.contains_count(id)),
            Scalar::InUnnest { probe, array, .. } => {
                self.contains_count(probe) || self.contains_count(array)
            }
            _ => false,
        }
    }

    fn reference(
        &mut self,
        scope: ScopeId,
        origin: Origin<'a>,
        binding: BindingId,
        slot: SlotId,
        depth: usize,
    ) -> ExprId {
        let s = &self.slots[slot.0];
        let id = ExprId(self.expressions.len());
        self.expressions.push(Expression {
            scope,
            origin,
            span: None,
            kind: Scalar::Ref {
                binding,
                slot,
                depth,
            },
            ty: s.ty.clone(),
            nulls: s.nulls,
            hazards: Hazards::default(),
        });
        id
    }

    fn resolve(
        &mut self,
        expr: &'a Expr,
        qualifier: Option<&Ident>,
        name: &Ident,
        ctx: &Context,
    ) -> Result<ExprId> {
        for (depth, frame) in std::iter::once(&ctx.frame)
            .chain(ctx.outer.iter().copied())
            .enumerate()
        {
            let mut found = None;
            let mut open = None;
            let mut qualified = false;
            for r in &frame.ranges {
                let alias = self.bindings[r.binding.0].alias.as_deref();
                let value = matches!(
                    self.bindings[r.binding.0].factor,
                    TableFactor::Unnest { .. }
                );
                if let Some(q) = qualifier {
                    if !alias.is_some_and(|a| q.matches(a)) {
                        continue;
                    }
                    if value {
                        return Err(Barrier::Unresolved);
                    }
                    qualified = true;
                } else if !value && alias.is_some_and(|a| name.matches(a)) {
                    // Range variables can themselves be struct-valued expressions.
                    return Err(Barrier::Ambiguous);
                }
                if let Some(source) = &r.open {
                    if open.replace((r, source)).is_some() {
                        return Err(Barrier::Ambiguous);
                    }
                }
                for &slot in &r.slots {
                    if self.slots[slot.0]
                        .name
                        .as_ref()
                        .is_some_and(|s| name.matches(s))
                        && found.replace((r.binding, slot)).is_some()
                    {
                        return Err(Barrier::Ambiguous);
                    }
                }
            }
            if let Some((r, source)) = open {
                if found.is_some() || (qualifier.is_none() && depth < ctx.outer.len()) {
                    return Err(Barrier::Ambiguous);
                }
                let nulls = if r.extended {
                    Nullability::Extended
                } else {
                    Nullability::MaybeNull
                };
                // Intern a demanded field without closing or ordering the layout.
                let slot = self
                    .slots
                    .iter()
                    .position(|s| {
                        matches!(s.origin,Lineage::Base(b) if b==r.binding)
                            && s.nulls == nulls
                            && s.name.as_ref().is_some_and(|n| name.matches(n))
                    })
                    .map(SlotId)
                    .unwrap_or_else(|| {
                        self.slot(Slot {
                            name: Some(name.value.clone()),
                            ty: Type::Column(source.clone(), name.value.to_ascii_lowercase()),
                            nulls,
                            origin: Lineage::Base(r.binding),
                        })
                    });
                found = Some((r.binding, slot));
            }
            if let Some((binding, slot)) = found {
                return Ok(self.reference(
                    ctx.frame.scope,
                    Origin::Syntax(expr),
                    binding,
                    slot,
                    depth,
                ));
            }
            // Never look past a shadowing alias, nor guess past a possible local field path.
            if qualified {
                return Err(Barrier::Unresolved);
            }
            if let Some(q) = qualifier {
                if frame.open()
                    || frame
                        .ranges
                        .iter()
                        .flat_map(|r| &r.slots)
                        .any(|s| self.slots[s.0].name.as_ref().is_some_and(|n| q.matches(n)))
                {
                    return Err(Barrier::Ambiguous);
                }
            }
        }
        Err(Barrier::Unresolved)
    }

    fn expr(&mut self, expr: &'a Expr, ctx: &Context) -> Result<ExprId> {
        use BinaryOperator::{And, Eq, Gt, GtEq, Lt, LtEq, NotEq, Or};
        use Domain::*;
        use Nullability::*;
        let mut hazards = Hazards::default();
        let (kind, ty, nulls) = match expr {
            Expr::Array {
                elements,
                element_type,
                ..
            } => {
                let values = elements
                    .iter()
                    .map(|e| self.expr(e, ctx))
                    .collect::<Result<Vec<_>>>()?;
                let domain = match element_type.as_deref() {
                    Some(DataType::Int64) => Int64,
                    Some(DataType::Bool) => Bool,
                    None => match values.first().map(|id| &self.expressions[id.0].ty) {
                        Some(Type::Known(d @ (Int64 | Bool | Float64))) => d.clone(),
                        _ => return Err(Barrier::Expression),
                    },
                    _ => return Err(Barrier::Expression),
                };
                if !values
                    .iter()
                    .all(|i| matches!(&self.expressions[i.0].ty, Type::Known(d) if d == &domain))
                {
                    return Err(Barrier::Expression);
                }
                (
                    Scalar::Array(values),
                    Type::Known(Array(Box::new(domain))),
                    NonNull,
                )
            }
            Expr::InUnnest {
                expr,
                array,
                negated,
            } => {
                let probe = self.expr(expr, ctx)?;
                let array = self.expr(array, ctx)?;
                let Type::Known(Array(d)) = &self.expressions[array.0].ty else {
                    return Err(Barrier::Expression);
                };
                hazards.unresolved = !matches!(&self.expressions[probe.0].ty,
                    Type::Known(t) if t == &**d && !matches!(t, String(_)));
                (
                    Scalar::InUnnest {
                        probe,
                        array,
                        negated: *negated,
                    },
                    Type::Known(Bool),
                    MaybeNull,
                )
            }
            Expr::Identifier(name) => return self.resolve(expr, None, name, ctx),
            Expr::CompoundIdentifier(parts) => {
                let [q, name] = parts.as_slice() else {
                    return Err(Barrier::Expression);
                };
                return self.resolve(expr, Some(q), name, ctx);
            }
            Expr::Literal(lit) => {
                let domain = match lit {
                    Literal::Int(n) if n.parse::<i64>().is_ok() => Int64,
                    Literal::Bool(_) => Bool,
                    Literal::Float(_) => Float64,
                    Literal::String(_) => String(None),
                    _ => return Err(Barrier::Expression),
                };
                (Scalar::Literal, Type::Known(domain), NonNull)
            }
            Expr::Nested(e) => {
                let id = self.expr(e, ctx)?;
                let inner = &self.expressions[id.0];
                (Scalar::Nested(id), inner.ty.clone(), inner.nulls)
            }
            Expr::Exists(query) => {
                let mut outer = vec![&ctx.frame];
                outer.extend_from_slice(ctx.outer);
                let subquery =
                    self.query(query, ctx.catalog, ctx.definitions, &outer, ctx.blocked)?;
                (Scalar::Exists(subquery), Type::Known(Bool), NonNull)
            }
            Expr::BinaryOp { left, op, right }
                if matches!(op, Eq | NotEq | Gt | Lt | GtEq | LtEq | And | Or) =>
            {
                let l = self.expr(left, ctx)?;
                let r = self.expr(right, ctx)?;
                let coercion = match (&self.expressions[l.0].ty, &self.expressions[r.0].ty) {
                    (Type::Known(Int64), Type::Known(Float64)) => Coercion::LeftToFloat,
                    (Type::Known(Float64), Type::Known(Int64)) => Coercion::RightToFloat,
                    (Type::Known(a), Type::Known(b)) if a == b && !matches!(a, String(_)) => {
                        Coercion::Identity
                    }
                    _ => Coercion::Unknown,
                };
                hazards.unresolved = coercion == Coercion::Unknown;
                (
                    Scalar::Binary(l, *op, r, coercion),
                    Type::Known(Bool),
                    MaybeNull,
                )
            }
            Expr::Cast {
                expr: e,
                data_type,
                safe,
                format: None,
                time_zone: None,
            } => {
                let domain = match data_type {
                    DataType::Int64 => Int64,
                    DataType::Float64 => Float64,
                    _ => return Err(Barrier::Expression),
                };
                hazards.may_error = !safe;
                (
                    Scalar::Cast(self.expr(e, ctx)?, *safe),
                    Type::Known(domain),
                    MaybeNull,
                )
            }
            Expr::Function(f) => {
                if f.over.is_some() {
                    return Err(Barrier::Window);
                }
                if f.distinct
                    || f.null_treatment.is_some()
                    || f.having.is_some()
                    || !f.order_by.is_empty()
                    || f.limit.is_some()
                    || f.no_parens
                {
                    return Err(Barrier::Expression);
                }
                match (f.upper_name().as_str(), f.args.as_slice()) {
                    ("COUNT", [FunctionArg::Wildcard]) => {
                        hazards.may_error = true;
                        (Scalar::CountStar, Type::Known(Int64), NonNull)
                    }
                    ("RAND", []) => {
                        hazards.volatile = true;
                        (Scalar::Rand, Type::Known(Float64), NonNull)
                    }
                    ("COLLATE", _) => return Err(Barrier::Collation),
                    _ => return Err(Barrier::Expression),
                }
            }
            _ => return Err(Barrier::Expression),
        };
        let id = ExprId(self.expressions.len());
        self.expressions.push(Expression {
            origin: Origin::Syntax(expr),
            span: None,
            scope: ctx.frame.scope,
            kind,
            ty,
            nulls,
            hazards,
        });
        Ok(id)
    }
}
