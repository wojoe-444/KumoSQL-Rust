//! The GoogleSQL type system: [`GType`], parsing from BigQuery type text, from the parser's
//! [`DataType`] and from dry-run schema [`Field`]s, and GoogleSQL's implicit coercion and
//! supertype rules (`docs/conversion_rules.md` in google/googlesql).
//!
//! Unknown is always preferred to wrong: a part of a type that nothing fixes is `None`
//! (`ARRAY<?>`), and every rule here answers "no" or "unknown" when it is not certain.
//!
//! Expressions carry an [`ExprType`]: a type plus, for literals, the literal kind GoogleSQL's
//! literal coercion depends on (`1` coerces to `NUMERIC`, a `INT64` column does not).

use std::collections::BTreeSet;
use std::fmt;

use kumosql_bq::dryrun::Field;
use kumosql_sql::ast::DataType;
use serde::{Deserialize, Serialize};

/// A GoogleSQL type. `Array` and `Range` hold their element (`None` when unknown), `Struct` its
/// fields in order; field names are part of the type and keep the case they were written in.
///
/// `Null` is the type of an untyped `NULL` (it coerces to every type and is `INT64` when nothing
/// coerces it). `Unknown` is a placeholder for a type nothing fixes; inference reports unknown
/// types as `None` and the constructors normalise `Some(Unknown)` parts to `None`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GType {
    Int64,
    Float64,
    Numeric,
    BigNumeric,
    Bool,
    String,
    Bytes,
    Date,
    Datetime,
    Time,
    Timestamp,
    Interval,
    Json,
    Geography,
    Int32,
    Uint32,
    Uint64,
    Float32,
    Uuid,
    Array(Option<Box<GType>>),
    Struct(Vec<StructField>),
    Range(Option<Box<GType>>),
    Null,
    Unknown,
}

/// One field of a `STRUCT`: an optional name and a type (`None` when unknown).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StructField {
    pub name: Option<String>,
    pub ty: Option<GType>,
}

impl StructField {
    pub fn new(name: impl Into<String>, ty: GType) -> Self {
        StructField {
            name: Some(name.into()),
            ty: normalise(Some(ty)),
        }
    }

    pub fn anonymous(ty: GType) -> Self {
        StructField {
            name: None,
            ty: normalise(Some(ty)),
        }
    }

    pub fn maybe(name: Option<String>, ty: Option<GType>) -> Self {
        StructField {
            name,
            ty: normalise(ty),
        }
    }
}

fn normalise(ty: Option<GType>) -> Option<GType> {
    match ty {
        Some(GType::Unknown) | None => None,
        other => other,
    }
}

/// The 14 scalar kinds BigQuery has.
pub const SCALAR_KINDS: [&str; 14] = [
    "INT64",
    "FLOAT64",
    "NUMERIC",
    "BIGNUMERIC",
    "BOOL",
    "STRING",
    "BYTES",
    "DATE",
    "DATETIME",
    "TIME",
    "TIMESTAMP",
    "INTERVAL",
    "JSON",
    "GEOGRAPHY",
];

/// GoogleSQL types BigQuery does not have; a column of one keeps it, but they are rarely computed with.
pub const GOOGLESQL_ONLY_KINDS: [&str; 5] = ["INT32", "UINT32", "UINT64", "FLOAT32", "UUID"];

/// Numeric kinds from most to least specific (the order supertype candidates are tried in).
pub const NUMERIC_ORDER: [&str; 8] = [
    "INT32",
    "UINT32",
    "INT64",
    "UINT64",
    "NUMERIC",
    "BIGNUMERIC",
    "FLOAT32",
    "FLOAT64",
];

const EXACT: [&str; 6] = [
    "INT32",
    "UINT32",
    "INT64",
    "UINT64",
    "NUMERIC",
    "BIGNUMERIC",
];

/// The supertypes of each numeric type (`docs/conversion_rules.md`, "Supertypes"); FLOAT32 is left out
/// where the documented examples disagree with the table.
fn numeric_supertypes(kind: &str) -> &'static [&'static str] {
    match kind {
        "INT32" => &["INT32", "INT64", "FLOAT64", "NUMERIC", "BIGNUMERIC"],
        "INT64" => &["INT64", "FLOAT64", "NUMERIC", "BIGNUMERIC"],
        "UINT32" => &[
            "UINT32",
            "INT64",
            "UINT64",
            "FLOAT64",
            "NUMERIC",
            "BIGNUMERIC",
        ],
        "UINT64" => &["UINT64", "FLOAT64", "NUMERIC", "BIGNUMERIC"],
        "FLOAT32" => &["FLOAT32", "FLOAT64"],
        "FLOAT64" => &["FLOAT64"],
        "NUMERIC" => &["NUMERIC", "BIGNUMERIC", "FLOAT64"],
        "BIGNUMERIC" => &["BIGNUMERIC", "FLOAT64"],
        _ => &[],
    }
}

/// Implicit coercion of any expression of a type (`docs/conversion_rules.md`, "Coerce to").
fn coerce_to(kind: &str) -> &'static [&'static str] {
    match kind {
        "INT32" => &["INT64", "NUMERIC", "BIGNUMERIC", "FLOAT64"],
        "INT64" => &["NUMERIC", "BIGNUMERIC", "FLOAT64"],
        "UINT32" => &["INT64", "UINT64", "NUMERIC", "BIGNUMERIC", "FLOAT64"],
        "UINT64" => &["NUMERIC", "BIGNUMERIC", "FLOAT64"],
        "NUMERIC" => &["BIGNUMERIC", "FLOAT64"],
        "BIGNUMERIC" => &["FLOAT64"],
        "FLOAT32" => &["FLOAT64"],
        "DATE" => &["DATETIME"],
        _ => &[],
    }
}

impl GType {
    /// `ARRAY<element>`.
    pub fn array(element: GType) -> GType {
        GType::Array(normalise(Some(element)).map(Box::new))
    }

    /// `ARRAY<element>` with a possibly unknown element.
    pub fn array_of(element: Option<GType>) -> GType {
        GType::Array(normalise(element).map(Box::new))
    }

    /// `RANGE<element>`.
    pub fn range(element: GType) -> GType {
        GType::Range(normalise(Some(element)).map(Box::new))
    }

    /// `RANGE<element>` with a possibly unknown element.
    pub fn range_of(element: Option<GType>) -> GType {
        GType::Range(normalise(element).map(Box::new))
    }

    /// `STRUCT<...>` of the fields.
    pub fn structure(fields: Vec<StructField>) -> GType {
        GType::Struct(fields)
    }

    /// `STRUCT<name type, ...>` from `(name, type)` pairs.
    pub fn struct_of<S: Into<String>>(fields: impl IntoIterator<Item = (S, GType)>) -> GType {
        GType::Struct(
            fields
                .into_iter()
                .map(|(n, t)| StructField::new(n, t))
                .collect(),
        )
    }

    /// The simple type a kind name stands for (`INT64`, `STRING`, ...); `None` for parameterized
    /// kinds and names that are not kinds.
    pub fn from_kind_name(kind: &str) -> Option<GType> {
        Some(match kind {
            "INT64" => GType::Int64,
            "FLOAT64" => GType::Float64,
            "NUMERIC" => GType::Numeric,
            "BIGNUMERIC" => GType::BigNumeric,
            "BOOL" => GType::Bool,
            "STRING" => GType::String,
            "BYTES" => GType::Bytes,
            "DATE" => GType::Date,
            "DATETIME" => GType::Datetime,
            "TIME" => GType::Time,
            "TIMESTAMP" => GType::Timestamp,
            "INTERVAL" => GType::Interval,
            "JSON" => GType::Json,
            "GEOGRAPHY" => GType::Geography,
            "INT32" => GType::Int32,
            "UINT32" => GType::Uint32,
            "UINT64" => GType::Uint64,
            "FLOAT32" => GType::Float32,
            "UUID" => GType::Uuid,
            _ => return None,
        })
    }

    /// The kind: `INT64`, `ARRAY`, `STRUCT`, ..., `NULL` for an untyped NULL and `?` for unknown.
    pub fn kind_name(&self) -> &'static str {
        match self {
            GType::Int64 => "INT64",
            GType::Float64 => "FLOAT64",
            GType::Numeric => "NUMERIC",
            GType::BigNumeric => "BIGNUMERIC",
            GType::Bool => "BOOL",
            GType::String => "STRING",
            GType::Bytes => "BYTES",
            GType::Date => "DATE",
            GType::Datetime => "DATETIME",
            GType::Time => "TIME",
            GType::Timestamp => "TIMESTAMP",
            GType::Interval => "INTERVAL",
            GType::Json => "JSON",
            GType::Geography => "GEOGRAPHY",
            GType::Int32 => "INT32",
            GType::Uint32 => "UINT32",
            GType::Uint64 => "UINT64",
            GType::Float32 => "FLOAT32",
            GType::Uuid => "UUID",
            GType::Array(_) => "ARRAY",
            GType::Struct(_) => "STRUCT",
            GType::Range(_) => "RANGE",
            GType::Null => "NULL",
            GType::Unknown => "?",
        }
    }

    pub fn is_numeric(&self) -> bool {
        NUMERIC_ORDER.contains(&self.kind_name())
    }

    /// INT32, UINT32, INT64, UINT64, NUMERIC or BIGNUMERIC.
    pub fn is_exact_numeric(&self) -> bool {
        EXACT.contains(&self.kind_name())
    }

    /// One of the 14 BigQuery scalar kinds.
    pub fn is_scalar(&self) -> bool {
        SCALAR_KINDS.contains(&self.kind_name())
    }

    pub fn is_array(&self) -> bool {
        matches!(self, GType::Array(_))
    }

    pub fn is_struct(&self) -> bool {
        matches!(self, GType::Struct(_))
    }

    /// Whether every part of the type is known.
    pub fn is_complete(&self) -> bool {
        match self {
            GType::Array(e) | GType::Range(e) => e.as_ref().is_some_and(|e| e.is_complete()),
            GType::Struct(fields) => fields
                .iter()
                .all(|f| f.ty.as_ref().is_some_and(GType::is_complete)),
            GType::Unknown => false,
            _ => true,
        }
    }

    /// The element of an ARRAY or RANGE, when known.
    pub fn element(&self) -> Option<&GType> {
        match self {
            GType::Array(e) | GType::Range(e) => e.as_deref(),
            _ => None,
        }
    }

    /// The fields of a STRUCT (empty for anything else).
    pub fn fields(&self) -> &[StructField] {
        match self {
            GType::Struct(fields) => fields,
            _ => &[],
        }
    }

    /// The type of the field `name` (case-insensitive); `None` when absent, unknown or ambiguous.
    pub fn field(&self, name: &str) -> Option<&GType> {
        let GType::Struct(fields) = self else {
            return None;
        };
        let mut found = fields.iter().filter(|f| {
            f.name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        });
        match (found.next(), found.next()) {
            (Some(f), None) => f.ty.as_ref(),
            _ => None,
        }
    }

    /// The type as BigQuery prints it; an unknown part prints as `?`.
    pub fn to_sql_string(&self) -> String {
        match self {
            GType::Array(e) => format!("ARRAY<{}>", part_sql(e.as_deref())),
            GType::Range(e) => format!("RANGE<{}>", part_sql(e.as_deref())),
            GType::Struct(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|f| {
                        let inner = part_sql(f.ty.as_ref());
                        match &f.name {
                            Some(name) if !name.is_empty() => format!("{} {inner}", quote(name)),
                            _ => inner,
                        }
                    })
                    .collect();
                format!("STRUCT<{}>", parts.join(", "))
            }
            other => other.kind_name().to_string(),
        }
    }

    /// Parse type text: GoogleSQL (`ARRAY<STRUCT<a INT64>>`) and BigQuery schema spellings (`INTEGER`,
    /// `FLOAT`, `BOOLEAN`, `RECORD`, `STRING(10)`, `NUMERIC(10, 2)`); `None` when it is not a type this
    /// module knows. `FLOAT` means FLOAT64 here, as in BigQuery schemas; the 32-bit float is `FLOAT32`.
    pub fn parse(text: &str) -> Option<GType> {
        let tokens = type_tokens(text)?;
        let mut reader = TypeReader { tokens, i: 0 };
        let ty = reader.read_type()?;
        (reader.i == reader.tokens.len()).then_some(ty)
    }

    /// The type of a parsed `DataType`; `None` when a part of it is not a type GoogleSQL fixes.
    pub fn from_data_type(data_type: &DataType) -> Option<GType> {
        Some(match data_type {
            DataType::Int64 => GType::Int64,
            DataType::Float64 => GType::Float64,
            DataType::Numeric(_) => GType::Numeric,
            DataType::BigNumeric(_) => GType::BigNumeric,
            DataType::Bool => GType::Bool,
            DataType::String(_) => GType::String,
            DataType::Bytes(_) => GType::Bytes,
            DataType::Date => GType::Date,
            DataType::Datetime => GType::Datetime,
            DataType::Time => GType::Time,
            DataType::Timestamp => GType::Timestamp,
            DataType::Interval => GType::Interval,
            DataType::Json => GType::Json,
            DataType::Geography => GType::Geography,
            DataType::Array(inner) => GType::array(GType::from_data_type(inner)?),
            DataType::Range(inner) => GType::range(GType::from_data_type(inner)?),
            DataType::Struct(fields) => {
                let mut out = Vec::with_capacity(fields.len());
                for f in fields {
                    let ty = GType::from_data_type(&f.data_type)?;
                    out.push(StructField::maybe(
                        f.name.as_ref().map(|n| n.value.clone()),
                        Some(ty),
                    ));
                }
                GType::Struct(out)
            }
            DataType::Other(name) => match name.to_ascii_uppercase().as_str() {
                "INT32" => GType::Int32,
                "UINT32" => GType::Uint32,
                "UINT64" => GType::Uint64,
                "FLOAT32" => GType::Float32,
                "UUID" => GType::Uuid,
                _ => return None,
            },
        })
    }

    /// The type of a BigQuery schema field: `RECORD`/`STRUCT` fields are structs of their sub-fields,
    /// `REPEATED` fields arrays; `None` when it is not known.
    pub fn from_field(field: &Field) -> Option<GType> {
        let kind = field.field_type.to_ascii_uppercase();
        let base = if kind == "RECORD" || kind == "STRUCT" {
            if field.fields.is_empty() {
                None
            } else {
                Some(GType::Struct(
                    field
                        .fields
                        .iter()
                        .map(|f| StructField::maybe(Some(f.name.clone()), GType::from_field(f)))
                        .collect(),
                ))
            }
        } else {
            GType::parse(&kind)
        };
        if field.mode.eq_ignore_ascii_case("REPEATED") {
            return base.map(GType::array);
        }
        base
    }
}

impl fmt::Display for GType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_sql_string())
    }
}

fn part_sql(t: Option<&GType>) -> String {
    t.map_or_else(|| "?".to_string(), GType::to_sql_string)
}

fn quote(name: &str) -> String {
    let mut chars = name.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain {
        name.to_string()
    } else {
        format!("`{name}`")
    }
}

// ------------------------------------------------------------------------ type text

fn kind_for_name(upper: &str) -> Option<&'static str> {
    Some(match upper {
        "INT64" | "INTEGER" | "INT" | "SMALLINT" | "BIGINT" | "TINYINT" | "BYTEINT" => "INT64",
        "FLOAT64" | "DOUBLE" | "FLOAT" => "FLOAT64",
        "NUMERIC" | "DECIMAL" => "NUMERIC",
        "BIGNUMERIC" | "BIGDECIMAL" => "BIGNUMERIC",
        "BOOL" | "BOOLEAN" => "BOOL",
        "STRING" => "STRING",
        "BYTES" => "BYTES",
        "DATE" => "DATE",
        "DATETIME" => "DATETIME",
        "TIME" => "TIME",
        "TIMESTAMP" => "TIMESTAMP",
        "INTERVAL" => "INTERVAL",
        "JSON" => "JSON",
        "GEOGRAPHY" => "GEOGRAPHY",
        "INT32" => "INT32",
        "UINT32" => "UINT32",
        "UINT64" => "UINT64",
        "FLOAT32" => "FLOAT32",
        "UUID" => "UUID",
        "ARRAY" => "ARRAY",
        "STRUCT" | "RECORD" => "STRUCT",
        "RANGE" => "RANGE",
        _ => return None,
    })
}

fn type_tokens(text: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '`' {
            let mut j = i + 1;
            let mut value = String::from("`");
            while j < chars.len() && chars[j] != '`' {
                if chars[j] == '\\' && j + 1 < chars.len() {
                    value.push(chars[j]);
                    j += 1;
                }
                value.push(chars[j]);
                j += 1;
            }
            if j >= chars.len() {
                return None;
            }
            value.push('`');
            tokens.push(value);
            i = j + 1;
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            tokens.push(chars[start..i].iter().collect());
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            tokens.push(chars[start..i].iter().collect());
        } else if matches!(c, '<' | '>' | ',' | '(' | ')') {
            tokens.push(c.to_string());
            i += 1;
        } else {
            return None;
        }
    }
    Some(tokens)
}

struct TypeReader {
    tokens: Vec<String>,
    i: usize,
}

impl TypeReader {
    fn peek(&self, offset: usize) -> Option<&str> {
        self.tokens.get(self.i + offset).map(String::as_str)
    }

    fn take(&mut self) -> Option<String> {
        let t = self.tokens.get(self.i).cloned();
        if t.is_some() {
            self.i += 1;
        }
        t
    }

    fn expect(&mut self, token: &str) -> Option<()> {
        (self.take()? == token).then_some(())
    }

    fn read_type(&mut self) -> Option<GType> {
        let name = self.take()?;
        let kind = kind_for_name(&name.to_ascii_uppercase())?;
        match kind {
            "ARRAY" | "RANGE" => {
                self.expect("<")?;
                let element = self.read_type()?;
                self.expect(">")?;
                Some(if kind == "ARRAY" {
                    GType::array(element)
                } else {
                    GType::range(element)
                })
            }
            "STRUCT" => {
                if self.peek(0) != Some("<") {
                    return None;
                }
                self.expect("<")?;
                let mut fields = Vec::new();
                while self.peek(0)? != ">" {
                    let mut name = None;
                    if !matches!(self.peek(1), Some("<" | "," | ">" | "(") | None) {
                        name = Some(self.take()?.trim_matches('`').to_string());
                    }
                    let ty = self.read_type()?;
                    fields.push(StructField::maybe(name, Some(ty)));
                    if self.peek(0) == Some(",") {
                        self.take();
                    }
                }
                self.expect(">")?;
                Some(GType::Struct(fields))
            }
            simple => {
                if self.peek(0) == Some("(") {
                    // STRING(10), NUMERIC(10, 2): parameters do not change the type
                    loop {
                        if self.take()? == ")" {
                            break;
                        }
                    }
                }
                GType::from_kind_name(simple)
            }
        }
    }
}

// ------------------------------------------------------------------- expression types

/// The literal kind GoogleSQL's literal coercion depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LiteralKind {
    /// An untyped `NULL` (INT64 when nothing coerces it).
    Null,
    Int,
    Float,
    String,
    Bytes,
    /// `[]` (ARRAY<INT64> when nothing coerces it).
    EmptyArray,
    /// A STRUCT constructor whose fields are all literals: its fields coerce like literals.
    Struct,
    /// A STRUCT constructor that may or may not be a literal; supertypes are trusted only when both
    /// readings agree.
    MaybeStruct,
}

/// An expression's static type: `ty` (`None` when unknown) and, for literals, the literal kind.
/// A struct literal keeps `parts`, its fields' own expression types.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ExprType {
    pub ty: Option<GType>,
    pub lit: Option<LiteralKind>,
    pub parts: Option<Vec<ExprType>>,
}

impl ExprType {
    /// Not known.
    pub fn unknown() -> Self {
        ExprType::default()
    }

    /// A value of type `t` that is not a literal.
    pub fn of(t: GType) -> Self {
        ExprType {
            ty: normalise(Some(t)),
            lit: None,
            parts: None,
        }
    }

    /// A value of type `t`, or unknown.
    pub fn known(t: Option<GType>) -> Self {
        ExprType {
            ty: normalise(t),
            lit: None,
            parts: None,
        }
    }

    /// A literal of type `t`.
    pub fn literal(t: GType, kind: LiteralKind) -> Self {
        ExprType {
            ty: Some(t),
            lit: Some(kind),
            parts: None,
        }
    }

    /// An untyped `NULL`.
    pub fn null_literal() -> Self {
        ExprType::literal(GType::Int64, LiteralKind::Null)
    }

    /// The same type, no longer a literal (a value read back from a column).
    pub fn plain(&self) -> Self {
        ExprType::known(self.ty.clone())
    }

    pub fn is_null_literal(&self) -> bool {
        self.lit == Some(LiteralKind::Null)
    }

    pub fn is_known(&self) -> bool {
        self.ty.is_some()
    }

    /// The kind name of the type, when known.
    pub fn kind(&self) -> Option<&'static str> {
        self.ty.as_ref().map(GType::kind_name)
    }

    /// The type a public value of this expression has: an untyped NULL is `GType::Null`.
    pub fn public_type(&self) -> Option<GType> {
        if self.is_null_literal() {
            Some(GType::Null)
        } else {
            self.ty.clone()
        }
    }

    fn from_public(t: &GType) -> Self {
        match t {
            GType::Null => ExprType::null_literal(),
            GType::Unknown => ExprType::unknown(),
            other => ExprType::of(other.clone()),
        }
    }
}

/// Whether a value of static type `t` coerces to `target` implicitly (GoogleSQL's coercion rules,
/// literal coercion included).
pub fn coercible(t: &ExprType, target: &GType) -> bool {
    let Some(ty) = &t.ty else {
        return false;
    };
    if matches!(target, GType::Unknown | GType::Null) {
        return false;
    }
    match t.lit {
        Some(LiteralKind::Null) => return true,
        Some(LiteralKind::EmptyArray) => return target.is_array(),
        _ => {}
    }
    if ty == target {
        return true;
    }
    let kind = target.kind_name();
    let literal_targets: &[&str] = match t.lit {
        Some(LiteralKind::Int) => &["INT32", "UINT32", "UINT64"],
        Some(LiteralKind::Float) => &["NUMERIC", "BIGNUMERIC", "FLOAT32"],
        Some(LiteralKind::String) => &["DATE", "DATETIME", "TIME", "TIMESTAMP"],
        _ => &[],
    };
    if literal_targets.contains(&kind) {
        return true;
    }
    coerce_to(ty.kind_name()).contains(&kind)
}

/// Whether a (non-literal) value of type `from` coerces to `to` implicitly. An untyped NULL
/// (`GType::Null`) coerces to every type; nothing coerces to an unknown type.
pub fn can_coerce(from: &GType, to: &GType) -> bool {
    coercible(&ExprType::from_public(from), to)
}

/// Whether a literal of `kind` coerces to `target` (`1` to NUMERIC, `'2024-01-01'` to DATE, `NULL`
/// to anything, `[]` to any ARRAY).
pub fn literal_can_coerce(kind: LiteralKind, target: &GType) -> bool {
    let own = match kind {
        LiteralKind::Null => GType::Int64,
        LiteralKind::Int => GType::Int64,
        LiteralKind::Float => GType::Float64,
        LiteralKind::String => GType::String,
        LiteralKind::Bytes => GType::Bytes,
        LiteralKind::EmptyArray => GType::array(GType::Int64),
        LiteralKind::Struct | LiteralKind::MaybeStruct => return false,
    };
    coercible(&ExprType::literal(own, kind), target)
}

/// The common supertype of values of the given types (`GType::Null` is an untyped NULL); `None`
/// when there is none or it is not certain. Only NULLs give `GType::Null`.
///
/// `INT64` and `FLOAT64` give `FLOAT64`, `DATE` and `DATETIME` give `DATETIME`, `STRING` and `INT64`
/// have none, nor do `DATETIME` and `TIMESTAMP`; `STRUCT`s are combined field by field (names from the
/// first) and `ARRAY`s that differ only in struct field names are one type.
pub fn common_supertype(types: &[GType]) -> Option<GType> {
    let ts: Vec<ExprType> = types.iter().map(ExprType::from_public).collect();
    let result = supertype(&ts)?;
    if result.is_null_literal() {
        Some(GType::Null)
    } else {
        result.ty
    }
}

const COERCING: [LiteralKind; 7] = [
    LiteralKind::Int,
    LiteralKind::Float,
    LiteralKind::String,
    LiteralKind::Null,
    LiteralKind::EmptyArray,
    LiteralKind::Struct,
    LiteralKind::MaybeStruct,
];

/// The type of a STRUCT constructor or tuple of `(name, type, is_bool_literal)` fields. All-literal
/// constructors are struct literals; one that has fields to coerce but may or may not be a literal
/// is `MaybeStruct`; the rest are plain values.
pub(crate) fn struct_value(fields: Vec<(Option<String>, ExprType, bool)>) -> ExprType {
    let st = GType::Struct(
        fields
            .iter()
            .map(|(n, t, _)| StructField::maybe(n.clone(), t.ty.clone()))
            .collect(),
    );
    if !fields
        .iter()
        .any(|(_, t, _)| t.lit.is_some_and(|l| COERCING.contains(&l)))
    {
        return ExprType::of(st);
    }
    let definite = fields.iter().all(|(_, t, is_bool)| {
        *is_bool
            || matches!(
                t.lit,
                Some(
                    LiteralKind::Int
                        | LiteralKind::Float
                        | LiteralKind::String
                        | LiteralKind::Null
                        | LiteralKind::Bytes
                        | LiteralKind::Struct
                )
            )
    });
    ExprType {
        ty: Some(st),
        lit: Some(if definite {
            LiteralKind::Struct
        } else {
            LiteralKind::MaybeStruct
        }),
        parts: Some(fields.into_iter().map(|(_, t, _)| t).collect()),
    }
}

/// The common supertype of expression types, with GoogleSQL's rules for literals; `None` when there
/// is none or it is not certain. The result is a literal only when every input is an untyped NULL or `[]`.
pub fn supertype(ts: &[ExprType]) -> Option<ExprType> {
    if ts.iter().any(|t| t.lit == Some(LiteralKind::MaybeStruct)) {
        let as_literal: Vec<ExprType> = ts
            .iter()
            .map(|t| {
                if t.lit == Some(LiteralKind::MaybeStruct) {
                    ExprType {
                        lit: Some(LiteralKind::Struct),
                        ..t.clone()
                    }
                } else {
                    t.clone()
                }
            })
            .collect();
        let as_value: Vec<ExprType> = ts
            .iter()
            .map(|t| {
                if t.lit == Some(LiteralKind::MaybeStruct) {
                    t.plain()
                } else {
                    t.clone()
                }
            })
            .collect();
        let a = supertype_inner(&as_literal);
        let b = supertype_inner(&as_value);
        return match (a, b) {
            (Some(a), Some(b)) if a == b => Some(a),
            _ => None,
        };
    }
    supertype_inner(ts)
}

fn supertype_inner(ts: &[ExprType]) -> Option<ExprType> {
    if ts.is_empty() || ts.iter().any(|t| t.ty.is_none()) {
        return None;
    }
    if ts.iter().all(ExprType::is_null_literal) {
        return Some(ExprType::null_literal());
    }
    let typed: Vec<&ExprType> = ts.iter().filter(|t| !t.is_null_literal()).collect();
    if typed.iter().all(|t| t.lit == Some(LiteralKind::EmptyArray)) {
        return Some(ExprType::literal(
            GType::array(GType::Int64),
            LiteralKind::EmptyArray,
        ));
    }
    let has_empty_array = typed.iter().any(|t| t.lit == Some(LiteralKind::EmptyArray));
    let typed: Vec<&ExprType> = typed
        .into_iter()
        .filter(|t| t.lit != Some(LiteralKind::EmptyArray))
        .collect();
    let ty = |t: &ExprType| t.ty.clone().expect("checked above");
    if has_empty_array && typed.iter().any(|t| !ty(t).is_array()) {
        return None;
    }
    if typed.iter().any(|t| ty(t).is_struct()) {
        return struct_supertype(&typed);
    }
    if !typed.is_empty()
        && typed.iter().all(|t| ty(t).is_array() && t.lit.is_none())
        && typed.iter().any(|t| t.ty != typed[0].ty)
    {
        // Arrays that differ only in struct field names are one type (the first one's names kept).
        let first = ty(typed[0]);
        return typed
            .iter()
            .all(|t| equivalent(&ty(t), &first))
            .then(|| typed[0].clone());
    }
    let non_literals: Vec<GType> = typed
        .iter()
        .filter(|t| t.lit.is_none())
        .map(|t| ty(t))
        .collect();
    let literals: Vec<&ExprType> = typed.iter().copied().filter(|t| t.lit.is_some()).collect();
    if !non_literals.is_empty() {
        let candidates = common_supertypes(&non_literals)?;
        for candidate in candidates {
            if allowed_supertype(&candidate, &typed)
                && literals.iter().all(|l| coercible(l, &candidate))
            {
                return Some(ExprType::of(candidate));
            }
        }
        return None;
    }
    let literal_types: Vec<GType> = literals.iter().map(|t| ty(t)).collect();
    let candidates = common_supertypes(&literal_types).unwrap_or_default();
    candidates
        .into_iter()
        .find(|c| allowed_supertype(c, &typed))
        .map(ExprType::of)
}

/// GoogleSQL (`GetCommonSuperTypeImpl`) accepts FLOAT64 as a supertype only when an input is floating
/// point, NUMERIC only when an input is NUMERIC, BIGNUMERIC only when one is BIGNUMERIC.
fn allowed_supertype(candidate: &GType, inputs: &[&ExprType]) -> bool {
    let required: &[&str] = match candidate {
        GType::Float64 => &["FLOAT32", "FLOAT64"],
        GType::Numeric => &["NUMERIC"],
        GType::BigNumeric => &["BIGNUMERIC"],
        _ => return true,
    };
    inputs
        .iter()
        .any(|t| t.kind().is_some_and(|k| required.contains(&k)))
}

/// `GetCommonStructSuperType`: field by field, with the field names of the first argument; a struct
/// literal's fields coerce as literals, any other struct's fields are typed values.
fn struct_supertype(typed: &[&ExprType]) -> Option<ExprType> {
    let structs: Vec<&GType> = typed
        .iter()
        .map(|t| t.ty.as_ref().expect("typed"))
        .collect();
    if structs.iter().any(|t| !t.is_struct()) {
        return None;
    }
    let width = structs[0].fields().len();
    if structs.iter().any(|t| t.fields().len() != width) {
        return None;
    }
    let views: Vec<Vec<ExprType>> = typed
        .iter()
        .map(|t| match (&t.lit, &t.parts) {
            (Some(LiteralKind::Struct), Some(parts)) => parts.clone(),
            _ => {
                t.ty.as_ref()
                    .expect("typed")
                    .fields()
                    .iter()
                    .map(|f| ExprType::known(f.ty.clone()))
                    .collect()
            }
        })
        .collect();
    if views.iter().any(|v| v.len() != width) {
        return None;
    }
    let mut fields = Vec::with_capacity(width);
    for (position, dominant) in structs[0].fields().iter().enumerate() {
        let column: Vec<ExprType> = views.iter().map(|v| v[position].clone()).collect();
        let inner = supertype(&column)?;
        let mut inner_type = inner.ty?;
        if views[0][position].is_null_literal() {
            inner_type = anonymous(&inner_type);
        }
        fields.push(StructField::maybe(dominant.name.clone(), Some(inner_type)));
    }
    Some(ExprType::of(GType::Struct(fields)))
}

/// The type with every STRUCT field name removed.
fn anonymous(t: &GType) -> GType {
    match t {
        GType::Struct(fields) => GType::Struct(
            fields
                .iter()
                .map(|f| StructField::maybe(None, f.ty.as_ref().map(anonymous)))
                .collect(),
        ),
        GType::Array(Some(e)) => GType::array(anonymous(e)),
        GType::Range(Some(e)) => GType::range(anonymous(e)),
        other => other.clone(),
    }
}

/// The common supertypes of non-literal types, most specific first; `None` when uncertain or none.
fn common_supertypes(types: &[GType]) -> Option<Vec<GType>> {
    let first = &types[0];
    if types.iter().all(|t| t == first) {
        if first.is_numeric() {
            let exact = first.is_exact_numeric();
            let supers = numeric_supertypes(first.kind_name());
            return Some(
                NUMERIC_ORDER
                    .iter()
                    .filter(|k| {
                        supers.contains(k) && (!exact || EXACT.contains(k) || **k == "FLOAT64")
                    })
                    .filter_map(|k| GType::from_kind_name(k))
                    .collect(),
            );
        }
        return Some(vec![first.clone()]);
    }
    let kinds: BTreeSet<&str> = types.iter().map(GType::kind_name).collect();
    if kinds.iter().all(|k| NUMERIC_ORDER.contains(k)) {
        if kinds.contains("UINT64") && (kinds.contains("INT32") || kinds.contains("INT64")) {
            return None; // documented as having no supertype
        }
        let common: Vec<&str> = NUMERIC_ORDER
            .iter()
            .copied()
            .filter(|k| {
                kinds
                    .iter()
                    .all(|kind| numeric_supertypes(kind).contains(k))
            })
            .collect();
        if kinds.iter().all(|k| EXACT.contains(k)) {
            let exact: Vec<&str> = common
                .iter()
                .copied()
                .filter(|k| EXACT.contains(k))
                .collect();
            if exact.is_empty() {
                return None;
            }
            let rest = common.iter().copied().filter(|k| !EXACT.contains(k));
            return Some(
                exact
                    .iter()
                    .copied()
                    .chain(rest)
                    .filter_map(GType::from_kind_name)
                    .collect(),
            );
        }
        let out: Vec<GType> = common
            .into_iter()
            .filter_map(GType::from_kind_name)
            .collect();
        return (!out.is_empty()).then_some(out);
    }
    if kinds.len() == 2 && kinds.contains("DATE") && kinds.contains("DATETIME") {
        // DATE coerces to DATETIME, so DATETIME is their supertype.
        return Some(vec![GType::Datetime]);
    }
    None
}

/// Whether expression types certainly have no common supertype (scalar types of different families).
pub fn incompatible(ts: &[ExprType]) -> bool {
    let scalar: Vec<&ExprType> = ts.iter().filter(|t| !t.is_null_literal()).collect();
    if scalar.is_empty() || scalar.iter().any(|t| t.ty.is_none()) {
        return false;
    }
    let mut families = BTreeSet::new();
    for t in scalar {
        let ty = t.ty.as_ref().expect("checked");
        if !ty.is_scalar() {
            return false;
        }
        if t.lit == Some(LiteralKind::String) {
            return false; // a string literal coerces to several types
        }
        families.insert(if ty.is_numeric() {
            "number"
        } else {
            ty.kind_name()
        });
    }
    families.len() > 1 && !families.iter().all(|f| *f == "DATE" || *f == "DATETIME")
}

/// Equal types, ignoring STRUCT field names.
pub fn equivalent(a: &GType, b: &GType) -> bool {
    match (a, b) {
        (GType::Array(x), GType::Array(y)) | (GType::Range(x), GType::Range(y)) => match (x, y) {
            (Some(x), Some(y)) => equivalent(x, y),
            (None, None) => true,
            _ => false,
        },
        (GType::Struct(x), GType::Struct(y)) => {
            x.len() == y.len()
                && x.iter().zip(y).all(|(f, g)| match (&f.ty, &g.ty) {
                    (Some(f), Some(g)) => equivalent(f, g),
                    (None, None) => true,
                    _ => false,
                })
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_round_trips_canonical_text() {
        for text in [
            "INT64",
            "ARRAY<STRUCT<a INT64, b ARRAY<STRING>>>",
            "STRUCT<INT64, STRING>",
            "RANGE<DATE>",
            "STRUCT<`a b` INT64>",
        ] {
            assert_eq!(GType::parse(text).unwrap().to_sql_string(), text);
        }
        assert_eq!(GType::parse("integer"), Some(GType::Int64));
        assert_eq!(GType::parse("FLOAT"), Some(GType::Float64));
        assert_eq!(GType::parse("STRING(10)"), Some(GType::String));
        assert_eq!(GType::parse("NUMERIC(10, 2)"), Some(GType::Numeric));
        assert_eq!(
            GType::parse("RECORD<x BOOLEAN>"),
            Some(GType::struct_of([("x", GType::Bool)]))
        );
        assert_eq!(GType::parse("STRUCT"), None);
        assert_eq!(GType::parse("FOO"), None);
        assert_eq!(GType::parse("ARRAY<INT64"), None);
        assert_eq!(GType::parse("INT64 extra"), None);
    }

    #[test]
    fn unknown_parts_print_as_question_marks() {
        assert_eq!(GType::array_of(None).to_sql_string(), "ARRAY<?>");
        assert_eq!(GType::array_of(Some(GType::Unknown)), GType::Array(None));
        assert!(!GType::array_of(None).is_complete());
        assert!(GType::array(GType::Int64).is_complete());
    }
}
