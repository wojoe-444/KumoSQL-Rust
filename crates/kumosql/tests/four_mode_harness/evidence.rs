//! What a result rests on, kept apart from where it is reported.
//!
//! Three questions are answered separately and never folded into one label:
//!
//! * **evidence mode**: which inputs the answer really used (query text, names and types,
//!   upstream definitions, authorized premises). It is not the mode the run was given: a mode
//!   adds inputs, and a proof that needed none of them is evidence of the weaker mode;
//! * **scope**: what the theorem quantifies over (`successful_results` when the prover lists that
//!   runtime errors are not modeled);
//! * **outcome**: the analyst outcome and the credit the result earns.
//!
//! Only an assumption this file knows to be harmless is let through. Everything else is an
//! undischarged premise and keeps a proof conditional.

use kumosql::prover::canonical::{
    is_using_premise, ERRORS_ASSUMPTION, NAN_ASSUMPTION, QUALIFIED_ASSUMPTION, ROUTINE_ASSUMPTION,
};
use kumosql::prover::smt::SAME_TIE_BREAKING_ASSUMPTION;
use kumosql::prover::{
    DECLARED_FACTS_NOTE, EXACT_ARITHMETIC_ASSUMPTION, OPERAND_ASSUMPTION, ORDER_ASSUMPTION,
};

/// The fixed-point wording of `kumosql-prover` (not exported). A change of wording only turns it
/// into an unknown assumption, which stays conditional.
const FIXED_POINT_ASSUMPTION: &str =
    "NUMERIC and BIGNUMERIC operations are assumed to have no rounding or overflow";

/// The inputs an answer used, weakest first. The names follow the run modes of the verdict
/// contract (docs/equivalence-contract.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EvidenceMode {
    SqlOnly,
    NamesAndTypes,
    UpstreamDerived,
    AuthorizedAssumptions,
}

impl EvidenceMode {
    pub fn name(self) -> &'static str {
        match self {
            EvidenceMode::SqlOnly => "sql_only",
            EvidenceMode::NamesAndTypes => "names_and_types",
            EvidenceMode::UpstreamDerived => "upstream_derived",
            EvidenceMode::AuthorizedAssumptions => "authorized_assumptions",
        }
    }
}

/// What one listed assumption is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// Names and types the caller supplied: not a contract.
    Schema,
    /// Runtime errors are not modeled: narrows the theorem to successful results.
    Scope,
    /// Declared keys, NOT NULL or foreign keys: an authorized premise.
    Declared,
    /// A premise the case itself states as discharged: authorized, and named as such.
    Discharged,
    /// A hypothesis about the world the prover adds (NaN, ties, routines, arithmetic, typing).
    /// It stays a premise until something discharges it.
    External(&'static str),
    /// Not a text this harness knows. A premise nobody has read stays a premise.
    Unknown,
}

impl Basis {
    /// The source vocabulary of the report.
    pub fn source(self) -> &'static str {
        match self {
            Basis::Schema => "schema",
            Basis::Scope => "scope",
            Basis::Declared => "declared_facts",
            Basis::Discharged => "discharged",
            Basis::External(_) => "external",
            Basis::Unknown => "unknown",
        }
    }

    /// Whether the assumption keeps a proof from being credited as assertion-free.
    pub fn is_open(self) -> bool {
        matches!(self, Basis::External(_) | Basis::Unknown)
    }

    pub fn is_authorized(self) -> bool {
        matches!(self, Basis::Declared | Basis::Discharged)
    }
}

/// Classify an assumption by its exact text. `discharged` holds the exact texts a case states as
/// discharged.
pub fn classify(assumption: &str, discharged: &[String]) -> Basis {
    if discharged.iter().any(|d| d == assumption) {
        return Basis::Discharged;
    }
    match assumption {
        a if a == ERRORS_ASSUMPTION => Basis::Scope,
        a if a == DECLARED_FACTS_NOTE => Basis::Declared,
        a if a == NAN_ASSUMPTION => Basis::External("nan"),
        a if a == SAME_TIE_BREAKING_ASSUMPTION => Basis::External("tie"),
        a if a == ROUTINE_ASSUMPTION => Basis::External("routine"),
        a if a == EXACT_ARITHMETIC_ASSUMPTION
            || a == FIXED_POINT_ASSUMPTION
            || a == OPERAND_ASSUMPTION
            || a == ORDER_ASSUMPTION =>
        {
            Basis::External("arithmetic")
        }
        a if is_using_premise(a) || a == QUALIFIED_ASSUMPTION => Basis::External("resolution"),
        // "T has exactly its declared columns (declared)", "a and b have the same T type (declared)"
        a if a.ends_with("(declared)")
            && (a.contains("has exactly its declared columns")
                || (a.contains(" have the same ") && a.contains(" type "))) =>
        {
            Basis::Schema
        }
        // "T.c is NOT NULL (declared)" is a contract, whatever its spelling suggests
        a if a.ends_with("is NOT NULL (declared)") => Basis::Declared,
        // "(c) is unique in T (declared key)", "T(c) references P(k) (declared foreign key)"
        a if a.ends_with("(declared key)") || a.ends_with("(declared foreign key)") => {
            Basis::Declared
        }
        // "T.c holds INT64 values (declared type)": the type the caller supplied
        a if a.ends_with(" values (declared type)")
            || a.ends_with(" values (declared type of a USING column)") =>
        {
            Basis::Schema
        }
        _ => Basis::Unknown,
    }
}

/// What a result earns. The raw outcome class stays what the prover said; this is the stricter
/// reading used for the credited metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credit {
    /// An assertion-free proof of successful results, or a refutation whose witness this
    /// harness checked itself.
    Credited,
    /// A proof that rests on something beyond the query text and supplied names and types.
    Conditional(String),
    /// A refutation this harness could not check (unevaluable or unsupported).
    Unchecked(String),
    NotCredited,
}

impl Credit {
    pub fn class(&self) -> &'static str {
        match self {
            Credit::Credited => "credited",
            Credit::Conditional(_) => "conditional",
            Credit::Unchecked(_) => "unchecked",
            Credit::NotCredited => "not_credited",
        }
    }

    pub fn why(&self) -> Option<&str> {
        match self {
            Credit::Conditional(w) | Credit::Unchecked(w) => Some(w),
            _ => None,
        }
    }
}
