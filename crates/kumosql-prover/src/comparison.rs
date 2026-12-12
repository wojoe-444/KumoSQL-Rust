//! Local comparison theorems for resolved scalar operands on their full domains.
//! A violation is a synthetic countermodel to one implication, never a query verdict.
//! No catalog access, expression simplification or inference from the opposite operand.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    Unknown,
    Int64,
    Numeric,
    BigNumeric,
    Bool,
    Date,
    DateTime,
    Time,
    Timestamp,
    Float64,
    BinaryString,
    UndCiString,
}

impl Domain {
    /// From a normalized [base type](crate::schema::base_type).
    /// A bare STRING declaration carries no resolved collation.
    pub fn from_base_type(name: &str) -> Self {
        use Domain::*;
        match name {
            "INT64" => Int64,
            "NUMERIC" => Numeric,
            "BIGNUMERIC" => BigNumeric,
            "BOOL" => Bool,
            "DATE" => Date,
            "DATETIME" => DateTime,
            "TIME" => Time,
            "TIMESTAMP" => Timestamp,
            "FLOAT64" => Float64,
            _ => Unknown,
        }
    }

    fn exact_numeric(self) -> bool {
        matches!(self, Self::Int64 | Self::Numeric | Self::BigNumeric)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relation {
    SqlEquality,
    NullSafeEquality,
    Grouping,
    ResultIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NullPair {
    /// SQL UNKNOWN, so an ON clause rejects the pair.
    SqlUnknown,
    Matches,
    Different,
}

/// For supported relations exactly one NULL never matches.
impl Relation {
    pub fn one_null(self) -> NullPair {
        match self {
            Self::SqlEquality => NullPair::SqlUnknown,
            _ => NullPair::Different,
        }
    }

    pub fn two_nulls(self) -> NullPair {
        match self {
            Self::SqlEquality => NullPair::SqlUnknown,
            _ => NullPair::Matches,
        }
    }
}

/// Static explanations only. No caller values enter the evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guarantee {
    Established(&'static str),
    Violated(&'static str),
    Unknown(&'static str),
}

impl Guarantee {
    pub fn established(self) -> bool {
        matches!(self, Self::Established(_))
    }
}

use Guarantee::{Established, Violated};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guarantees {
    /// Identical non-NULL values match. Numeric identity is mathematical,
    /// strings use exact spelling, NaNs form one class and both zeros agree.
    /// Compatible with coverage based on that identity. Supplies no row,
    /// non-nullability, or evidence about other conjuncts.
    pub coverage_compatible: Guarantee,
    /// A TRUE match implies original value identity (including two NULLs).
    pub reflects_identity: Guarantee,
    /// M(k1,p) AND M(k2,p) implies group_equivalent(k1,k2) in the
    /// original KEY domain. Requires one row per group for a row bound.
    pub at_most_one_group: Guarantee,
}

impl Guarantees {
    fn uniform(reason: Guarantee) -> Self {
        Self {
            coverage_compatible: reason,
            reflects_identity: reason,
            at_most_one_group: reason,
        }
    }
}

/// Original key and probe domains, plus the resolved domain *after* coercion.
/// Only direct comparisons are modeled. Never pass a folded expression's type
/// in place of its original domain. Grouping and result identity do no casts.
pub fn compare(key: Domain, probe: Domain, effective: Domain, relation: Relation) -> Guarantees {
    use Domain::*;
    use Relation::*;
    if [key, probe, effective].contains(&Unknown) {
        return Guarantees::uniform(Guarantee::Unknown("unresolved type or collation"));
    }
    let same = key == probe && key == effective;
    if matches!(relation, Grouping | ResultIdentity) && !same {
        return Guarantees::uniform(Guarantee::Unknown(
            "observation requires one original domain",
        ));
    }
    let exact = Established("same exact scalar domain");
    let mut g = Guarantees::uniform(exact);
    if same && relation == ResultIdentity {
        return Guarantees::uniform(Established("exact returned values within a single type"));
    }
    if same && key == Float64 {
        g = Guarantees::uniform(Established("NaNs group together and signed zeros agree"));
        if relation == SqlEquality {
            g.coverage_compatible = Violated("NaN = NaN is FALSE");
        }
        return g;
    }
    let string = |d| matches!(d, BinaryString | UndCiString);
    if string(key) && string(probe) && effective == UndCiString {
        g.coverage_compatible = Established("identical spellings compare equal");
        g.reflects_identity = Violated("'A' and 'a' match under und:ci");
        g.at_most_one_group = if key == BinaryString {
            Violated("binary keys 'A' and 'a' both match probe 'a' under und:ci")
        } else {
            Established("comparison and grouping use the same und:ci equivalence")
        };
        return g;
    }
    if same {
        return g;
    }
    let widens = |d| {
        d == effective
            || matches!(
                (d, effective),
                (Int64, Numeric | BigNumeric) | (Numeric, BigNumeric)
            )
    };
    if key.exact_numeric() && probe.exact_numeric() && widens(key) && widens(probe) {
        return Guarantees::uniform(Established("exact decimal widening of both operands"));
    }
    if effective == Float64 && matches!((key, probe), (Int64, Float64) | (Float64, Int64)) {
        g.coverage_compatible = Established("an integer already equal to a float is representable");
        g.reflects_identity = Violated("INT64 9007199254740993 rounds to FLOAT64 9007199254740992");
        g.at_most_one_group = if key == Int64 {
            Violated(
                "INT64 keys 9007199254740992 and 9007199254740993 match FLOAT64 9007199254740992",
            )
        } else {
            Established("only the probe rounds, a matching float key is fixed")
        };
        return g;
    }
    Guarantees::uniform(Guarantee::Unknown("unsupported comparison or coercion"))
}

/// Each slot represents a distinct required key position. Supply None for an
/// uncovered position. A component collision alone cannot refute a tuple bound
/// (other predicates or dependencies might exclude the pair).
pub fn composite_bound(parts: &[Option<Guarantees>]) -> Guarantee {
    if parts.is_empty()
        || parts
            .iter()
            .any(|g| !g.is_some_and(|v| v.at_most_one_group.established()))
    {
        Guarantee::Unknown("missing group implication for a required component")
    } else {
        Established("every required component lies in one group")
    }
}

/// Fully specified transforms, on successful evaluations. Strings are binary.
/// Concat takes a pair of non-NULL strings without a separator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transform {
    Rename(Domain),
    Widen { from: Domain, to: Domain },
    LowerBinaryString,
    DateOfUtcTimestamp,
    CoalesceInt64Zero,
    RoundNumericToUnits,
    ConcatBinaryStrings,
    Int64ToFloat64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transfer {
    /// Equal inputs imply equal outputs under grouping (including NULL).
    pub preserves: Guarantee,
    /// Equal outputs imply equal inputs under grouping (injectivity).
    pub reflects: Guarantee,
    /// Output is NULL iff the input is NULL.
    pub null_faithful: Guarantee,
}

impl Transform {
    pub fn transfer(self) -> Transfer {
        use Transform::*;
        let yes = Established("deterministic on input groups");
        let mut t = Transfer {
            preserves: yes,
            reflects: yes,
            null_faithful: Established("strict and non-NULL on non-NULL inputs"),
        };
        t.reflects = match self {
            Rename(d) if d != Domain::Unknown => Established("unchanged value and domain"),
            Widen { from, to }
                if from != to
                    && from.exact_numeric()
                    && to.exact_numeric()
                    && compare(from, to, to, Relation::SqlEquality)
                        .reflects_identity
                        .established() =>
            {
                Established("exact decimal widening")
            }
            Rename(_) | Widen { .. } => {
                let reason = Guarantee::Unknown("unresolved domain or unsupported widening");
                return Transfer {
                    preserves: reason,
                    reflects: reason,
                    null_faithful: reason,
                };
            }
            LowerBinaryString => Violated("LOWER('A') = LOWER('a') = 'a'"),
            DateOfUtcTimestamp => {
                Violated("UTC midnight and noon on 2000-01-01 have the same date")
            }
            CoalesceInt64Zero => {
                t.null_faithful = Violated("NULL maps to 0");
                Violated("NULL and 0 both map to 0")
            }
            RoundNumericToUnits => Violated("1.1 and 1.2 both round to 1"),
            ConcatBinaryStrings => Violated("('ab','c') and ('a','bc') both yield 'abc'"),
            Int64ToFloat64 => {
                compare(
                    Domain::Int64,
                    Domain::Float64,
                    Domain::Float64,
                    Relation::SqlEquality,
                )
                .reflects_identity
            }
        };
        t
    }
}
