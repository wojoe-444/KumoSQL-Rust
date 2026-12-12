//! Local theorem, for successful results. Each RHS group contributes
//! at most one row. Two matches for a fixed left row agree on every grouping
//! component, hence are that same row. This says nothing about error freedom,
//! join elimination, or what the consumer can observe.
use super::*;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct MatchEvidence {
    pub(super) probe: SlotId,
    key: SlotId,
    equality: ExprId,
}

/// Ordinary equality must imply grouping
/// equality for two matches against the same probe. NULL never matches.
/// This fragment has no widening or collation rules.
fn compatible(probe: &Type, key: &Type, group: &Type, coercion: Coercion) -> bool {
    coercion == Coercion::Identity
        && [probe, key, group]
            .into_iter()
            .all(|t| matches!(t, Type::Known(Domain::Int64)))
        && {
            use crate::comparison::{compare, Domain::Int64, Relation::SqlEquality};
            compare(Int64, Int64, Int64, SqlEquality)
                .at_most_one_group
                .established()
        }
}

/// The same comparison with its operands exchanged.
fn mirrored(coercion: Coercion) -> Coercion {
    match coercion {
        Coercion::LeftToFloat => Coercion::RightToFloat,
        Coercion::RightToFloat => Coercion::LeftToFloat,
        other => other,
    }
}

impl Plan<'_> {
    pub(super) fn direct(&self, id: ExprId) -> Option<SlotId> {
        match self.expressions[id.0].kind {
            Scalar::Ref { slot, depth: 0, .. } => Some(slot),
            _ => None,
        }
    }

    pub(super) fn projected(&self, slot: SlotId) -> Option<SlotId> {
        let Lineage::Output(id) = self.slots[slot.0].origin else {
            return None;
        };
        self.direct(id)
    }

    pub(super) fn grouped_join_bound(&self, join: NodeId) -> Option<Vec<MatchEvidence>> {
        let Op::Join {
            left, right, on, ..
        } = self.nodes[join.0].op
        else {
            return None;
        };
        let rhs = &self.nodes[right.0];
        let Op::Read { definition, .. } = rhs.op else {
            return None;
        };
        let def = &self.nodes[definition.0];
        let mut matches = vec![];
        self.equalities(on, &self.nodes[left.0], rhs, &mut matches)?;
        let mut evidence = vec![];
        let mut require = |index: usize, group: SlotId| {
            let key = rhs.slots[index];
            let &(probe, _, equality, coercion) =
                matches.iter().find(|(_, slot, _, _)| *slot == key)?;
            compatible(
                &self.slots[probe.0].ty,
                &self.slots[key.0].ty,
                &self.slots[group.0].ty,
                coercion,
            )
            .then_some(())?;
            evidence.push(MatchEvidence {
                probe,
                key,
                equality,
            });
            Some(())
        };
        match &def.op {
            Op::Distinct(_) => {
                for (i, &slot) in def.slots.iter().enumerate() {
                    require(i, self.projected(slot)?)?;
                }
            }
            Op::Group(_, Grouping::Keys(keys)) => {
                for &expr in keys {
                    let group = self.direct(expr)?;
                    let i = def
                        .slots
                        .iter()
                        .position(|&s| self.projected(s) == Some(group))?;
                    require(i, group)?;
                }
            }
            _ => return None,
        }
        (!evidence.is_empty()).then_some(evidence)
    }

    /// Each coercion is reported relative to (probe, key), whatever the ON operand order.
    pub(super) fn equalities(
        &self,
        id: ExprId,
        left: &Node,
        right: &Node,
        out: &mut Vec<(SlotId, SlotId, ExprId, Coercion)>,
    ) -> Option<()> {
        match self.expressions[id.0].kind {
            Scalar::Nested(inner) => self.equalities(inner, left, right, out),
            Scalar::Binary(a, BinaryOperator::And, b, _) => {
                self.equalities(a, left, right, out)?;
                self.equalities(b, left, right, out)
            }
            Scalar::Binary(a, BinaryOperator::Eq, b, c) => {
                let (a, b) = (self.direct(a)?, self.direct(b)?);
                let (probe, key, c) = if left.slots.contains(&a) && right.slots.contains(&b) {
                    (a, b, c)
                } else if left.slots.contains(&b) && right.slots.contains(&a) {
                    (b, a, mirrored(c))
                } else {
                    return None;
                };
                out.push((probe, key, id, c));
                Some(())
            }
            _ => None,
        }
    }
}
