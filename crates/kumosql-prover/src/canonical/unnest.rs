//! UNNEST is a lateral, bag-producing range. Never sort or deduplicate its
//! input, even when no offset is selected. Membership has different semantics.
use super::*;

pub(super) fn has_expansion(s: &Select) -> bool {
    fn expands(f: &TableFactor) -> bool {
        match f {
            TableFactor::Unnest { .. } => true,
            TableFactor::NestedJoin { table, .. } => chain(table),
            _ => false,
        }
    }
    fn chain(t: &TableWithJoins) -> bool {
        expands(&t.relation) || t.joins.iter().any(|j| expands(&j.relation))
    }
    s.from.iter().any(chain)
}

impl Canon<'_> {
    pub(super) fn bind_value(&mut self, name: &mut Option<Ident>, offset: bool) {
        let orig = name
            .as_ref()
            .map(|a| a.value.to_lowercase())
            .or_else(|| offset.then(|| "offset".into()));
        if let Some(o) = &orig {
            self.orig_aliases.insert(o.clone());
        }
        let alias = self.fresh_alias();
        *name = Some(Ident::new(alias.clone()));
        self.aliases.insert(
            alias.clone(),
            AliasInfo {
                table: None,
                derived: false,
            },
        );
        self.top().sources.push(Source {
            orig,
            alias,
            // An element may expose struct fields. The offset never does.
            columns: offset.then(Vec::new),
            value: true,
        });
    }

    pub(super) fn check_expansion(&self, s: &mut Select) -> CResult<()> {
        let scope = self.scopes.last().expect("scope");
        if scope.has_using
            || s.from.iter().any(|t| {
                matches!(t.relation, TableFactor::NestedJoin { .. })
                    || t.joins.iter().any(|j| {
                        matches!(j.relation, TableFactor::NestedJoin { .. })
                            || matches!(j.kind, JoinKind::Right | JoinKind::Full)
                    })
            })
        {
            return unsupported("UNNEST with USING, nested, RIGHT or FULL joins");
        }
        let mut names = HashSet::new();
        for source in &scope.sources {
            if let Some(name) = &source.orig {
                if !names.insert(name)
                    || (source.value
                        && scope
                            .sources
                            .iter()
                            .any(|s| s.columns.as_ref().is_some_and(|cs| cs.contains(name))))
                {
                    return unsupported("ambiguous UNNEST element or offset binding");
                }
            }
        }
        // A scalar element contributes its alias to *, whereas a struct expands
        // into fields. Renaming the range would silently change output names.
        if s.projection
            .iter()
            .any(|i| matches!(i, SelectItem::Wildcard(_)))
        {
            let [TableWithJoins {
                relation: TableFactor::Unnest { array, .. },
                joins,
            }] = s.from.as_slice()
            else {
                return unsupported("SELECT * over a join with UNNEST");
            };
            if !joins.is_empty()
                || !matches!(s.projection.as_slice(), [SelectItem::Wildcard(o)]
                if o.except.is_empty() && o.replace.is_empty())
            {
                return unsupported("modified or mixed SELECT * over UNNEST");
            }
            if scope.sources.len() == 1 && scope.sources[0].orig.is_none() {
                // Anonymous on both sides. Keep the unknown layout opaque.
                return Ok(());
            }
            if !matches!(array.unnested(), Expr::Array { elements, element_type: None, .. }
                if !elements.is_empty() && elements.iter().all(|e| matches!(e, Expr::Literal(_))))
            {
                return unsupported("SELECT * over UNNEST requires a known element layout");
            }
            s.projection = scope
                .sources
                .iter()
                .map(|src| {
                    let name = src.orig.clone().ok_or_else(|| {
                        CanonError::Unsupported(
                            "anonymous UNNEST with offset under SELECT *".into(),
                        )
                    })?;
                    Ok(SelectItem::Expr {
                        expr: Expr::Identifier(Ident::new(name)),
                        alias: None,
                    })
                })
                .collect::<CResult<_>>()?;
        }
        Ok(())
    }

    pub(super) fn membership(&mut self, x: Expr, array: Expr, negated: bool) -> CResult<Expr> {
        // Mixed literals can have a different common supertype in the array
        // constructor. Keep typed arrays and empty arrays intact as well.
        if let Expr::Array {
            elements,
            element_type: None,
            ..
        } = &array
        {
            if !elements.is_empty()
                && elements.iter().all(
                    |e| matches!(e, Expr::Literal(Literal::Int(n)) if n.parse::<i64>().is_ok()),
                )
            {
                self.step("IN UNNEST of INT64 literals to IN list");
                return self.norm_expr(Expr::InList {
                    expr: Box::new(x),
                    list: elements.clone(),
                    negated,
                });
            }
        }
        Ok(Expr::InUnnest {
            expr: Box::new(x),
            array: Box::new(array),
            negated,
        })
    }

    pub(super) fn norm_membership_filter(&mut self, mut e: Expr) -> CResult<Expr> {
        self.rewrite_membership(&mut e)?;
        self.norm_expr(e)
    }

    fn rewrite_membership(&mut self, e: &mut Expr) -> CResult<()> {
        // Only positive WHERE conjuncts observe just the TRUE set. NOT and
        // projections distinguish a NULL membership result from EXISTS = FALSE.
        match e {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => {
                self.rewrite_membership(left)?;
                self.rewrite_membership(right)?;
            }
            Expr::Exists(q) => {
                if let Some((probe, array)) = membership_test(q, &self.aliases) {
                    self.step("EXISTS equality over UNNEST to positive membership filter");
                    *e = self.membership(probe, array, false)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn expansion(q: &Query) -> Option<(&Select, &Expr, &Ident)> {
    let s = mergeable(q)?;
    let [TableWithJoins {
        relation:
            TableFactor::Unnest {
                array,
                alias: Some(alias),
                with_offset: None,
            },
        ..
    }] = s.from.as_slice()
    else {
        return None;
    };
    Some((s, array, alias))
}

pub(super) fn projected_elements(q: &Query) -> Option<Expr> {
    let (s, array, alias) = expansion(q)?;
    let [SelectItem::Expr {
        expr: Expr::Identifier(id),
        ..
    }] = s.projection.as_slice()
    else {
        return None;
    };
    (s.where_clause.is_none() && id == alias).then(|| array.clone())
}

fn membership_test(q: &Query, aliases: &HashMap<String, AliasInfo>) -> Option<(Expr, Expr)> {
    let (s, array, alias) = expansion(q)?;
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Eq,
        right,
    } = s.where_clause.as_ref()?
    else {
        return None;
    };
    for (value, probe) in [(left, right), (right, left)] {
        // An unqualified field could belong to a struct element. Only lift
        // a literal or a resolved path rooted in a different range.
        if matches!(&**value, Expr::Identifier(id) if id == alias)
            && (matches!(&**probe, Expr::Literal(_))
                || matches!(&**probe, Expr::CompoundIdentifier(p) if p[0] != *alias && aliases.contains_key(&p[0].value)))
        {
            return Some(((**probe).clone(), array.clone()));
        }
    }
    None
}
