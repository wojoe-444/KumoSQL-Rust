//! Overload resolution on the generated table.
//!
//! The data comes from the table. The algorithm does not: it is a hand-written port of GoogleSQL's
//! `FunctionResolver` signature loop, `FunctionSignatureMatcher` cost accounting,
//! `SignatureMatchResult::IsCloserMatchThan`, `Coercer::GetCommonSuperTypeImpl` and the literal
//! coercion rules in `coercer.cc`, at the primary pin. Comments name the upstream function each
//! step follows. Anything outside the modelled subset returns [`Outcome::Unsupported`] rather than
//! a guess.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::model::{ArgType, Cardinality, Cast, Function, Signature, Table};

/// A type in the resolver: a simple kind (GoogleSQL spelling: `DOUBLE`, `FLOAT`) or an ARRAY.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Ty {
    Simple(String),
    Array(Box<Ty>),
}

impl Ty {
    pub fn simple(kind: &str) -> Ty {
        Ty::Simple(kind.to_string())
    }

    pub fn array(element: Ty) -> Ty {
        Ty::Array(Box::new(element))
    }

    /// The `TypeKind` name.
    pub fn kind(&self) -> &str {
        match self {
            Ty::Simple(k) => k,
            Ty::Array(_) => "ARRAY",
        }
    }

    /// Parses `INT64`, `ARRAY<DOUBLE>`; GoogleSQL spellings.
    pub fn parse(text: &str) -> Option<Ty> {
        let t = text.trim();
        if let Some(inner) = t.strip_prefix("ARRAY<").and_then(|r| r.strip_suffix('>')) {
            return Ty::parse(inner).map(Ty::array);
        }
        (!t.is_empty()
            && t.chars()
                .all(|c| c == '_' || c.is_ascii_uppercase() || c.is_ascii_digit()))
        .then(|| Ty::simple(t))
    }

    /// BigQuery spelling: `DOUBLE` is FLOAT64 and `FLOAT` is FLOAT32.
    pub fn bigquery(&self) -> String {
        match self {
            Ty::Simple(k) => match k.as_str() {
                "DOUBLE" => "FLOAT64".to_string(),
                "FLOAT" => "FLOAT32".to_string(),
                other => other.to_string(),
            },
            Ty::Array(e) => format!("ARRAY<{}>", e.bigquery()),
        }
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ty::Simple(k) => f.write_str(k),
            Ty::Array(e) => write!(f, "ARRAY<{e}>"),
        }
    }
}

/// A function argument as the resolver sees it (`InputArgumentType`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "form", content = "type", rename_all = "snake_case")]
pub enum Input {
    /// A non-literal value, or a literal with an explicit type (`CAST(1 AS INT64)`, `DATE '...'`).
    Typed(Ty),
    /// An untyped literal: the parser gives INT64, DOUBLE, STRING, BYTES or BOOL.
    Literal(Ty),
    /// An untyped `NULL` (typed INT64 until coerced).
    Null,
    /// An untyped `[]` (typed `ARRAY<INT64>` until coerced).
    EmptyArray,
}

impl Input {
    /// The argument's own type (`InputArgumentType::type()`).
    pub fn own_type(&self) -> Ty {
        match self {
            Input::Typed(t) | Input::Literal(t) => t.clone(),
            Input::Null => Ty::simple("INT64"),
            Input::EmptyArray => Ty::array(Ty::simple("INT64")),
        }
    }

    fn untyped(&self) -> bool {
        matches!(self, Input::Null | Input::EmptyArray)
    }
}

impl fmt::Display for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Input::Typed(t) => write!(f, "{t}"),
            Input::Literal(t) => write!(f, "{t} literal"),
            Input::Null => f.write_str("NULL"),
            Input::EmptyArray => f.write_str("[]"),
        }
    }
}

/// Product mode and language features.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub external: bool,
    /// `None` means every feature except the `FEATURE_DISABLE_*` ones (GoogleSQL's MAXIMUM).
    pub features: Option<BTreeSet<String>>,
}

impl Profile {
    pub fn enabled(&self, feature: &str) -> bool {
        match &self.features {
            Some(set) => set.contains(feature),
            None => !feature.starts_with("FEATURE_DISABLE_"),
        }
    }

    /// Reads a `--product_mode=... --enabled_language_features=NONE,+X,...` flag list.
    pub fn from_flags(name: &str, flags: &[String]) -> Result<Profile, String> {
        let mut external = None;
        let mut features = None;
        for f in flags {
            if let Some(mode) = f.strip_prefix("--product_mode=") {
                external = Some(mode == "external");
            } else if let Some(list) = f.strip_prefix("--enabled_language_features=") {
                if list == "MAXIMUM" {
                    features = None;
                } else {
                    let mut items = list.split(',');
                    if items.next() != Some("NONE") {
                        return Err(format!("{name}: feature list must start with NONE: {list}"));
                    }
                    let mut set = BTreeSet::new();
                    for item in items {
                        let plain = item
                            .strip_prefix('+')
                            .ok_or_else(|| format!("{name}: feature `{item}` without +"))?;
                        set.insert(format!("FEATURE_{plain}"));
                    }
                    features = Some(set);
                }
            }
        }
        Ok(Profile {
            name: name.to_string(),
            external: external.ok_or_else(|| format!("{name}: no product mode"))?,
            features,
        })
    }

    pub fn with_feature(&self, name: &str, feature: &str) -> Profile {
        let mut p = self.clone();
        p.name = name.to_string();
        if let Some(set) = &mut p.features {
            set.insert(feature.to_string());
        }
        p
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Resolved {
        signature: String,
        args: Vec<Ty>,
        result: Ty,
    },
    /// No signature matches: GoogleSQL reports "No matching signature".
    NoMatch,
    /// Outside what the table or the resolver models.
    Unsupported { why: String },
}

/// `SignatureMatchResult`, without the parts the sample never uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Cost {
    non_literals_coerced: i32,
    non_literals_distance: i32,
    literals_coerced: i32,
    literals_distance: i32,
}

impl Cost {
    /// `SignatureMatchResult::IsCloserMatchThan`.
    fn closer_than(&self, other: &Cost) -> bool {
        (
            self.non_literals_coerced,
            self.non_literals_distance,
            self.literals_coerced,
            self.literals_distance,
        ) < (
            other.non_literals_coerced,
            other.non_literals_distance,
            other.literals_coerced,
            other.literals_distance,
        )
    }
}

/// The generated table with lookups.
pub struct Resolver<'a> {
    pub table: &'a Table,
    casts: BTreeMap<(&'a str, &'a str), &'a Cast>,
    cost: BTreeMap<&'a str, i32>,
}

impl<'a> Resolver<'a> {
    pub fn new(table: &'a Table) -> Resolver<'a> {
        Resolver {
            table,
            casts: table
                .casts
                .iter()
                .map(|c| ((c.from.as_str(), c.to.as_str()), c))
                .collect(),
            cost: table
                .type_kinds
                .iter()
                .map(|k| (k.kind.as_str(), k.cost))
                .collect(),
        }
    }

    fn kind_cost(&self, kind: &str) -> i32 {
        self.cost.get(kind).copied().unwrap_or(0)
    }

    /// `Type::GetTypeCoercionCost`.
    fn coercion_cost(&self, to: &Ty, from: &Ty) -> i32 {
        (self.kind_cost(to.kind()) - self.kind_cost(from.kind())).abs()
    }

    /// `GetCastProperty`, with its VARIANT gate.
    pub fn cast(&self, from: &str, to: &str, profile: &Profile) -> Option<&'a Cast> {
        if (from == "VARIANT" || to == "VARIANT")
            && from != to
            && !profile.enabled("FEATURE_VARIANT_TYPE")
        {
            return None;
        }
        self.casts.get(&(from, to)).copied()
    }

    /// `SimpleType::IsSupportedType` (and ARRAY of a supported element).
    pub fn supported(&self, ty: &Ty, profile: &Profile) -> bool {
        match ty {
            Ty::Array(e) => self.supported(e, profile),
            Ty::Simple(kind) => {
                let Some(s) = self.table.type_support.iter().find(|s| &s.kind == kind) else {
                    return false;
                };
                !(profile.external && s.internal_only)
                    && s.requires_feature
                        .as_deref()
                        .is_none_or(|f| profile.enabled(f))
                    && !s
                        .disabled_by_feature
                        .as_deref()
                        .is_some_and(|f| profile.enabled(f))
            }
        }
    }

    /// Implicit coercion of a non-literal (`Coercer::Context::TypeCoercesTo`, simple types and
    /// ARRAYs only).
    pub fn type_coerces(&self, from: &Ty, to: &Ty, profile: &Profile) -> bool {
        if from == to {
            return true;
        }
        match (from, to) {
            (Ty::Simple(f), Ty::Simple(t)) => {
                self.cast(f, t, profile).is_some_and(|c| c.cast.implicit())
            }
            // ArrayCoercesTo: only equivalent arrays, unless FEATURE_CAST_DIFFERENT_ARRAY_TYPES.
            _ => false,
        }
    }

    /// Coercion of an untyped literal of type `literal` (`LiteralCoercesTo` and
    /// `CoercesFromLiteralForBuiltinSimpleTypes`).
    pub fn literal_coerces(&self, literal: &Ty, to: &Ty, profile: &Profile) -> bool {
        if self.type_coerces(literal, to, profile) {
            return true;
        }
        let (Ty::Simple(f), Ty::Simple(t)) = (literal, to) else {
            return false;
        };
        if f == "STRING"
            && t == "BYTES"
            && profile.enabled("FEATURE_IMPLICIT_COERCION_STRING_LITERAL_TO_BYTES")
        {
            return true;
        }
        self.cast(f, t, profile).is_some_and(|c| c.cast.literal())
    }

    /// Explicit `CAST` (`SupportsExplicitCast`): every entry in the cast table.
    pub fn explicit_cast(&self, from: &Ty, to: &Ty, profile: &Profile) -> bool {
        match (from, to) {
            (Ty::Simple(f), Ty::Simple(t)) => self.cast(f, t, profile).is_some(),
            _ => from == to,
        }
    }

    /// `Coercer::Context::CoercesTo` for one argument.
    pub fn coerces(&self, input: &Input, to: &Ty, profile: &Profile) -> bool {
        match input {
            Input::Null => true,
            Input::EmptyArray => matches!(to, Ty::Array(_)),
            Input::Literal(t) => self.literal_coerces(t, to, profile),
            Input::Typed(t) => self.type_coerces(t, to, profile),
        }
    }

    fn supertypes_of(&self, ty: &Ty) -> Vec<Ty> {
        let mut out = vec![ty.clone()];
        if let Ty::Simple(k) = ty {
            if let Some(list) = self.table.derived.supertypes.get(k) {
                out.extend(list.iter().map(|s| Ty::simple(s)));
            }
        }
        out
    }

    /// `Coercer::GetCommonSuperTypeImpl` for simple types and ARRAYs. `Err` when outside the model.
    pub fn supertype(&self, inputs: &[Input], profile: &Profile) -> Result<Option<Ty>, String> {
        if inputs.is_empty() {
            return Ok(None);
        }
        if inputs
            .iter()
            .any(|i| matches!(i, Input::Typed(Ty::Array(_)) | Input::Literal(Ty::Array(_))))
        {
            // GetCommonArraySuperType: modelled only for arrays that are already equal.
            let arrays: BTreeSet<Ty> = inputs
                .iter()
                .filter(|i| !i.untyped())
                .map(Input::own_type)
                .collect();
            if arrays.len() == 1 && arrays.iter().all(|t| matches!(t, Ty::Array(_))) {
                return Ok(arrays.into_iter().next());
            }
            return Err("supertype of different ARRAY types is not modelled".to_string());
        }
        let typed: Vec<&Input> = inputs.iter().filter(|i| !i.untyped()).collect();
        if typed.is_empty() {
            return Ok(Some(if inputs.contains(&Input::EmptyArray) {
                Ty::array(Ty::simple("INT64"))
            } else {
                Ty::simple("INT64")
            }));
        }
        if inputs.contains(&Input::EmptyArray) {
            return Err("an untyped [] mixed with typed arguments is not modelled".to_string());
        }
        let dominant = typed[0].own_type();
        if typed.iter().all(|i| i.own_type() == dominant) {
            return Ok(Some(dominant));
        }
        let non_literals: Vec<Ty> = typed
            .iter()
            .filter_map(|i| match i {
                Input::Typed(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        if non_literals.is_empty() {
            // Supertype of the literal types, taken as non-literals, dominant first.
            let mut seen = Vec::new();
            for t in std::iter::once(dominant).chain(typed.iter().map(|i| i.own_type())) {
                if !seen.contains(&t) {
                    seen.push(t);
                }
            }
            let as_typed: Vec<Input> = seen.into_iter().map(Input::Typed).collect();
            return self.supertype(&as_typed, profile);
        }
        let lists: Vec<Vec<Ty>> = non_literals.iter().map(|t| self.supertypes_of(t)).collect();
        let common: Vec<Ty> = if lists.len() == 1 {
            lists[0].clone()
        } else {
            lists[0]
                .iter()
                .filter(|t| lists[1..].iter().all(|l| l.contains(t)))
                .cloned()
                .collect()
        };
        let kinds: BTreeSet<String> = typed
            .iter()
            .map(|i| i.own_type().kind().to_string())
            .collect();
        let has_float = kinds.contains("FLOAT") || kinds.contains("DOUBLE");
        for candidate in common {
            let guard = match candidate.kind() {
                "DOUBLE" => has_float,
                "NUMERIC" => kinds.contains("NUMERIC"),
                "BIGNUMERIC" => kinds.contains("BIGNUMERIC"),
                _ => true,
            };
            if !guard {
                continue;
            }
            if typed
                .iter()
                .filter(|i| matches!(i, Input::Literal(_)))
                .all(|i| self.coerces(i, &candidate, profile))
            {
                return Ok(Some(candidate));
            }
        }
        Ok(None)
    }

    pub fn function(&self, name: &str) -> Option<&'a Function> {
        let lower = name.to_ascii_lowercase();
        self.table
            .functions
            .iter()
            .find(|f| f.name == lower || f.alias.as_deref() == Some(lower.as_str()))
    }

    fn signature_enabled(&self, sig: &Signature, profile: &Profile) -> bool {
        let fixed_ok = |t: &ArgType| match t {
            ArgType::Fixed(text) => Ty::parse(text).is_some_and(|ty| self.supported(&ty, profile)),
            _ => true,
        };
        sig.required_features.iter().all(|f| profile.enabled(f))
            && fixed_ok(&sig.result)
            && sig.args.iter().all(|a| fixed_ok(&a.ty))
    }

    /// The signature argument each input binds to, or `None` when the count does not fit.
    fn bind(sig: &Signature, n: usize) -> Result<Option<Vec<&ArgType>>, String> {
        let required = sig
            .args
            .iter()
            .filter(|a| a.cardinality == Cardinality::Required)
            .count();
        let optional = sig
            .args
            .iter()
            .filter(|a| a.cardinality == Cardinality::Optional)
            .count();
        let repeated: Vec<usize> = sig
            .args
            .iter()
            .enumerate()
            .filter(|(_, a)| a.cardinality == Cardinality::Repeated)
            .map(|(i, _)| i)
            .collect();
        if repeated.len() > 1 || (optional > 0 && !repeated.is_empty()) {
            return Err(format!("{}: argument shape not modelled", sig.id));
        }
        if let Some(&r) = repeated.first() {
            if n < required.max(1) {
                return Ok(None);
            }
            let times = n - required;
            let mut out = Vec::with_capacity(n);
            for (i, a) in sig.args.iter().enumerate() {
                if i == r {
                    out.extend(std::iter::repeat_n(&a.ty, times));
                } else {
                    out.push(&a.ty);
                }
            }
            return Ok(Some(out));
        }
        if sig.args[..required]
            .iter()
            .any(|a| a.cardinality != Cardinality::Required)
        {
            return Err(format!(
                "{}: optional argument before a required one",
                sig.id
            ));
        }
        if n < required || n > required + optional {
            return Ok(None);
        }
        Ok(Some(sig.args[..n].iter().map(|a| &a.ty).collect()))
    }

    /// Resolves a call (`FunctionResolver::FindMatchingSignature`).
    pub fn resolve(&self, name: &str, inputs: &[Input], profile: &Profile) -> Outcome {
        let Some(function) = self.function(name) else {
            return Outcome::Unsupported {
                why: format!("{name} is not in the sample"),
            };
        };
        if let Some(i) = inputs
            .iter()
            .find(|i| !self.supported(&i.own_type(), profile))
        {
            return Outcome::Unsupported {
                why: format!(
                    "argument type {i} does not exist in profile {}",
                    profile.name
                ),
            };
        }
        let mut best: Option<(Cost, &Signature, Vec<Ty>, Ty)> = None;
        for sig in &function.signatures {
            if !self.signature_enabled(sig, profile) {
                continue;
            }
            match self.match_signature(function, sig, inputs, profile) {
                Err(why) => return Outcome::Unsupported { why },
                Ok(None) => {}
                Ok(Some((cost, args, result))) => {
                    if best.as_ref().is_none_or(|(b, ..)| cost.closer_than(b)) {
                        best = Some((cost, sig, args, result));
                    }
                }
            }
        }
        match best {
            Some((_, sig, args, result)) => Outcome::Resolved {
                signature: sig.id.clone(),
                args,
                result,
            },
            // A signature the generator could not represent might have matched, so
            // "no match" is not a claim the table can make for this function.
            None if !function.dropped.is_empty() => Outcome::Unsupported {
                why: format!(
                    "no represented signature matches and {} has {} signature(s) not represented",
                    function.name,
                    function.dropped.len()
                ),
            },
            None => Outcome::NoMatch,
        }
    }

    /// `FunctionSignatureMatcher::SignatureMatches` plus `CheckArgumentConstraints`.
    #[allow(clippy::type_complexity)]
    fn match_signature(
        &self,
        function: &Function,
        sig: &Signature,
        inputs: &[Input],
        profile: &Profile,
    ) -> Result<Option<(Cost, Vec<Ty>, Ty)>, String> {
        let Some(bound) = Self::bind(sig, inputs.len())? else {
            return Ok(None);
        };
        let mut any1 = Vec::new();
        let mut array_any1 = Vec::new();
        for (input, at) in inputs.iter().zip(&bound) {
            match at {
                ArgType::Fixed(text) => {
                    let target =
                        Ty::parse(text).ok_or_else(|| format!("unparsable type {text}"))?;
                    let equivalent = input.own_type() == target;
                    if !equivalent
                        && !(function.arguments_are_coercible
                            && self.coerces(input, &target, profile))
                    {
                        return Ok(None);
                    }
                }
                ArgType::Any1 => any1.push(input.clone()),
                ArgType::ArrayAny1 => array_any1.push(input.clone()),
            }
        }
        let templated = !any1.is_empty() || !array_any1.is_empty();
        if templated && !function.arguments_are_coercible {
            return Err(format!("{}: templated and not coercible", function.name));
        }
        let t1 = match (any1.is_empty(), array_any1.is_empty()) {
            (true, true) => None,
            (false, true) => match self.supertype(&any1, profile)? {
                Some(t) => Some(t),
                None => return Ok(None),
            },
            (true, false) => match self.supertype(&array_any1, profile)? {
                Some(Ty::Array(e)) => Some(*e),
                Some(_) => return Ok(None),
                None => return Ok(None),
            },
            (false, false) => return Err(format!("{}: ANY_1 and ARRAY_ANY_1 both bound", sig.id)),
        };
        let concrete = |at: &ArgType| -> Result<Ty, String> {
            Ok(match at {
                ArgType::Fixed(text) => {
                    Ty::parse(text).ok_or_else(|| format!("unparsable type {text}"))?
                }
                ArgType::Any1 => t1.clone().ok_or("ANY_1 result with no argument")?,
                ArgType::ArrayAny1 => {
                    Ty::array(t1.clone().ok_or("ARRAY_ANY_1 result with no argument")?)
                }
            })
        };
        let args: Vec<Ty> = bound
            .iter()
            .map(|a| concrete(a))
            .collect::<Result<_, _>>()?;
        let result = concrete(&sig.result)?;
        if !self.supported(&result, profile) {
            return Ok(None);
        }
        // TypeSetImplicitlyCoercesTo: every templated argument must coerce to the inferred type.
        for ((input, at), target) in inputs.iter().zip(&bound).zip(&args) {
            if !matches!(at, ArgType::Fixed(_)) && !self.coerces(input, target, profile) {
                return Ok(None);
            }
        }
        if let Some(c) = &sig.constraint {
            if !inputs.iter().any(|i| {
                c.any_argument_of_kind
                    .iter()
                    .any(|k| k == i.own_type().kind())
            }) {
                return Ok(None);
            }
        }
        let mut cost = Cost::default();
        for (input, target) in inputs.iter().zip(&args) {
            if input.own_type() == *target {
                continue;
            }
            match input {
                Input::Null | Input::EmptyArray => {
                    cost.literals_coerced += 1;
                    cost.literals_distance += 1; // GetNullLiteralCoercionCost
                }
                Input::Literal(t) => {
                    cost.literals_coerced += 1;
                    cost.literals_distance += self.coercion_cost(target, t);
                }
                Input::Typed(t) => {
                    cost.non_literals_coerced += 1;
                    cost.non_literals_distance += self.coercion_cost(target, t);
                }
            }
        }
        Ok(Some((cost, args, result)))
    }
}
