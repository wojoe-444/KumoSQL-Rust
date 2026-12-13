//! The generated table: what the generator writes and the resolver reads.
//!
//! Every field is data extracted from the pinned upstream files. Nothing here is computed from
//! KumoSQL's own rules. `derived` is recomputed from `type_kinds` and `casts` by the generator, the
//! same way GoogleSQL builds its supertype map at startup, so a refresh diff shows its effect.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const GENERATOR_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table {
    pub generator: Generator,
    pub source: Source,
    /// `TypeKindInfo` in `type.cc`: coercion cost, supertype specificity and simplicity.
    pub type_kinds: Vec<TypeKind>,
    /// `GetSimpleTypeKindInfo` in `simple_type.cc`: when a simple type exists.
    pub type_support: Vec<TypeSupport>,
    /// `InitializeGoogleSQLCasts` in `cast.cc`.
    pub casts: Vec<Cast>,
    /// The sample's function registrations, in the order `pin.json` lists them.
    pub functions: Vec<Function>,
    /// Derived from `type_kinds` and `casts` exactly as `CreateBuiltinSuperTypesMap` does.
    pub derived: Derived,
    /// Upstream behaviour the generator saw but could not represent as data, one line each.
    pub not_represented: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Generator {
    pub name: String,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub repository: String,
    pub release: Option<String>,
    pub commit: String,
    pub licence: String,
    /// `(path, sha256, bytes)` of every input read.
    pub inputs: Vec<(String, String, u64)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeKind {
    pub kind: String,
    pub cost: i32,
    pub specificity: i32,
    pub simple: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeSupport {
    pub kind: String,
    /// Unavailable in `PRODUCT_EXTERNAL`.
    pub internal_only: bool,
    /// Exists only when this language feature is enabled.
    pub requires_feature: Option<String>,
    /// Disappears when this language feature is enabled.
    pub disabled_by_feature: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CastKind {
    Implicit,
    Explicit,
    ExplicitOrLiteral,
    ExplicitOrLiteralOrParameter,
}

impl CastKind {
    pub fn parse(token: &str) -> Option<CastKind> {
        Some(match token {
            "IMPLICIT" => CastKind::Implicit,
            "EXPLICIT" => CastKind::Explicit,
            "EXPLICIT_OR_LITERAL" => CastKind::ExplicitOrLiteral,
            "EXPLICIT_OR_LITERAL_OR_PARAMETER" => CastKind::ExplicitOrLiteralOrParameter,
            _ => return None,
        })
    }

    /// `SupportsImplicitCoercion`.
    pub fn implicit(self) -> bool {
        self == CastKind::Implicit
    }

    /// `SupportsLiteralCoercion`.
    pub fn literal(self) -> bool {
        self != CastKind::Explicit
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cast {
    pub from: String,
    pub to: String,
    pub cast: CastKind,
    /// `Type::GetTypeCoercionCost(to, from)`.
    pub cost: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cardinality {
    Required,
    Optional,
    Repeated,
}

/// A signature argument or result: a concrete type, or a template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgType {
    Fixed(String),
    /// `ARG_KIND_EXPR_ANY_1`.
    Any1,
    /// `ARG_KIND_EXPR_ARRAY_ANY_1`: `ARRAY<T1>`.
    ArrayAny1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Arg {
    #[serde(rename = "type")]
    pub ty: ArgType,
    pub cardinality: Cardinality,
}

/// A post-match argument constraint (`CheckHas...Argument`): at least one input argument has one
/// of these kinds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Constraint {
    pub check: String,
    pub any_argument_of_kind: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    pub id: String,
    pub result: ArgType,
    pub args: Vec<Arg>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constraint: Option<Constraint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Function {
    pub name: String,
    pub mode: String,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub arguments_are_coercible: bool,
    pub signatures: Vec<Signature>,
    /// Function options with behaviour in C++ code (not applied by the resolver).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub code_hooks: Vec<String>,
    /// Signatures left out, with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Derived {
    /// Simple kind to its implicit supertypes, most specific first (`GetSuperTypesOfBuiltinType`).
    pub supertypes: BTreeMap<String, Vec<String>>,
}
