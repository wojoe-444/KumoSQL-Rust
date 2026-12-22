//! `kumosql business-checks`: the typed business checks of `kumosql-checks` behind one strict,
//! versioned JSON request.
//!
//! A request names each check with an `id` and a `check` kind: `join_match` and
//! `disjoint_keys` ([`kumosql_checks::relational`]), `period_overlap`
//! ([`kumosql_checks::periods`]) and `invoice_reconciliation`
//! ([`kumosql_checks::reconciliation`]), plus `period_calendar` and `calendar_integrity`
//! ([`kumosql_checks::calendar`]). The answer is one zero-row BigQuery query per check, in request
//! order, each also as a Dataform assertion. Nothing is run: the document says `"executed":
//! false`, and generating a query is not evidence that it ran or that the rule holds.
//!
//! Parsing is stricter than serde's defaults. Duplicate keys, unknown fields (also inside filter
//! predicates) and arrays given in place of objects are rejected. Error messages name the check
//! by its position and the input field by its schema name. They never repeat a table, column,
//! id, filter literal or other value from the request.

use std::collections::BTreeSet;
use std::fmt;
use std::io::Read;
use std::path::Path;

use kumosql_checks::calendar::{CalendarIntegrity, FiscalYear, PeriodCalendar};
use kumosql_checks::periods::PeriodOverlap;
use kumosql_checks::reconciliation::{AmountType, InvoiceReconciliation, TotalsReading};
use kumosql_checks::relational::{DisjointKeysCheck, JoinMatchCheck, RelationalError};
use kumosql_checks::{BusinessCheckSql, CheckOptions, TypedCheckError};
use kumosql_facts::FactError;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::{display_name, require_file, CliError, Command, Envelope, ErrorKind};

/// The `request` value of every v1 request.
pub const BUSINESS_CHECKS_REQUEST: &str = "kumosql/business-checks-request/v1";

/// The JSON Schema (draft 2020-12) of a v1 request, as shipped in
/// `schemas/v1/requests/business-checks.schema.json`. The parser enforces it and more (unique
/// keys, unique ids, structural validation of each check).
pub const BUSINESS_CHECKS_REQUEST_SCHEMA: &str =
    include_str!("../schemas/v1/requests/business-checks.schema.json");

/// The largest request, in UTF-8 bytes.
pub const MAX_BUSINESS_CHECKS_BYTES: usize = 1024 * 1024;

/// The most checks in one request.
pub const MAX_BUSINESS_CHECKS: usize = 256;

/// The longest check id, in characters.
pub const MAX_CHECK_ID_CHARS: usize = 128;

/// The check kinds, as written in `check`.
pub const BUSINESS_CHECK_KINDS: [&str; 6] = [
    "join_match",
    "disjoint_keys",
    "period_overlap",
    "invoice_reconciliation",
    "period_calendar",
    "calendar_integrity",
];

/// One typed business check, tagged by `check` in JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "check", rename_all = "snake_case")]
pub enum BusinessCheck {
    /// Every in-scope child row matches between `min` and `max` in-scope parent rows.
    JoinMatch(JoinMatchCheck),
    /// No key tuple occurs in scope on both sides.
    DisjointKeys(DisjointKeysCheck),
    /// Effective periods of one entity never overlap.
    PeriodOverlap(PeriodOverlap),
    /// Each invoice total equals the sum of its lines, within a tolerance.
    InvoiceReconciliation(InvoiceReconciliation),
    /// A period column is complete, unduplicated, continuous or fresh against a calendar.
    PeriodCalendar(PeriodCalendar),
    /// A calendar table has one row per period and no overlap or hole.
    CalendarIntegrity(CalendarIntegrity),
}

impl BusinessCheck {
    /// The `check` tag.
    pub fn kind(&self) -> &'static str {
        match self {
            BusinessCheck::JoinMatch(_) => BUSINESS_CHECK_KINDS[0],
            BusinessCheck::DisjointKeys(_) => BUSINESS_CHECK_KINDS[1],
            BusinessCheck::PeriodOverlap(_) => BUSINESS_CHECK_KINDS[2],
            BusinessCheck::InvoiceReconciliation(_) => BUSINESS_CHECK_KINDS[3],
            BusinessCheck::PeriodCalendar(_) => BUSINESS_CHECK_KINDS[4],
            BusinessCheck::CalendarIntegrity(_) => BUSINESS_CHECK_KINDS[5],
        }
    }

    /// The generated query, through the check's own library function. `identity` names the
    /// columns that identify a child row of a join check.
    fn generate(&self, identity: &[String]) -> Result<Generated, Refusal> {
        let mut options = CheckOptions::new();
        Ok(match self {
            BusinessCheck::JoinMatch(c) => {
                if !identity.is_empty() {
                    let columns = identity.iter().map(String::as_str);
                    options = options.identity(c.child.relation.clone(), columns);
                }
                let sql = c.violation_sql(&options).map_err(Refusal::Relational)?;
                let script = sql.standalone();
                Generated::new(sql.kind, sql.description, sql.sql, sql.columns, script)
            }
            BusinessCheck::DisjointKeys(c) => {
                let sql = c.violation_sql(&options).map_err(Refusal::Relational)?;
                let script = sql.standalone();
                Generated::new(sql.kind, sql.description, sql.sql, sql.columns, script)
            }
            BusinessCheck::PeriodOverlap(c) => {
                let sql = c.violation_sql().map_err(Refusal::Typed)?;
                let script = sql.standalone();
                Generated::new(sql.kind, sql.description, sql.sql, sql.columns, script)
            }
            BusinessCheck::InvoiceReconciliation(c) => {
                let sql = c.violation_sql().map_err(Refusal::Typed)?;
                let script = sql.standalone();
                Generated::new(sql.kind, sql.description, sql.sql, sql.columns, script)
            }
            BusinessCheck::PeriodCalendar(c) => {
                Generated::from_typed(c.violation_sql().map_err(Refusal::Typed)?)
            }
            BusinessCheck::CalendarIntegrity(c) => {
                Generated::from_typed(c.violation_sql().map_err(Refusal::Typed)?)
            }
        })
    }
}

impl From<JoinMatchCheck> for BusinessCheck {
    fn from(value: JoinMatchCheck) -> Self {
        BusinessCheck::JoinMatch(value)
    }
}

impl From<DisjointKeysCheck> for BusinessCheck {
    fn from(value: DisjointKeysCheck) -> Self {
        BusinessCheck::DisjointKeys(value)
    }
}

impl From<PeriodOverlap> for BusinessCheck {
    fn from(value: PeriodOverlap) -> Self {
        BusinessCheck::PeriodOverlap(value)
    }
}

impl From<InvoiceReconciliation> for BusinessCheck {
    fn from(value: InvoiceReconciliation) -> Self {
        BusinessCheck::InvoiceReconciliation(value)
    }
}

impl From<PeriodCalendar> for BusinessCheck {
    fn from(value: PeriodCalendar) -> Self {
        BusinessCheck::PeriodCalendar(value)
    }
}

impl From<CalendarIntegrity> for BusinessCheck {
    fn from(value: CalendarIntegrity) -> Self {
        BusinessCheck::CalendarIntegrity(value)
    }
}

/// A check and the caller's name for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedCheck {
    /// Unique within a request; echoed in the answer, never in an error message.
    pub id: String,
    pub check: BusinessCheck,
    /// For a `join_match`: the columns that identify a child row. The query then returns one row
    /// per child row that breaks the rule, with these columns, and not one per key.
    pub identity: Vec<String>,
    /// For an `invoice_reconciliation`: the SQL types of the two amount columns. The answer then
    /// says whether zero rows would mean that the totals are exactly equal.
    pub amount_types: Option<AmountTypes>,
}

/// The declared SQL types of the amounts of an `invoice_reconciliation`. KumoSQL does not check
/// them against the tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmountTypes {
    pub headers: AmountType,
    pub lines: AmountType,
}

impl NamedCheck {
    pub fn new(id: impl Into<String>, check: impl Into<BusinessCheck>) -> Self {
        NamedCheck {
            id: id.into(),
            check: check.into(),
            identity: Vec::new(),
            amount_types: None,
        }
    }

    /// Return one row per bad child row of a `join_match`, with these columns.
    pub fn with_identity(mut self, columns: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.identity = columns.into_iter().map(Into::into).collect();
        self
    }

    /// Declare the amount types of an `invoice_reconciliation`.
    pub fn with_amount_types(mut self, headers: AmountType, lines: AmountType) -> Self {
        self.amount_types = Some(AmountTypes { headers, lines });
        self
    }

    /// `identity` and `amount_types` each belong to one kind of check.
    fn options_fit(&self) -> Result<(), &'static str> {
        if !self.identity.is_empty() && !matches!(self.check, BusinessCheck::JoinMatch(_)) {
            return Err("only a join_match check takes \"identity\"");
        }
        if self.amount_types.is_some()
            && !matches!(self.check, BusinessCheck::InvoiceReconciliation(_))
        {
            return Err("only an invoice_reconciliation check takes \"amount_types\"");
        }
        Ok(())
    }
}

/// A v1 request built in Rust. [`BusinessChecksRequest::to_json`] writes the JSON that
/// [`business_checks_json`] reads back.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BusinessChecksRequest {
    pub checks: Vec<NamedCheck>,
}

impl BusinessChecksRequest {
    /// The request as v1 JSON text.
    pub fn to_json(&self) -> String {
        let checks: Vec<Value> = self
            .checks
            .iter()
            .map(|named| {
                let mut entry = Map::new();
                entry.insert("id".into(), Value::String(named.id.clone()));
                if let Ok(Value::Object(fields)) = serde_json::to_value(&named.check) {
                    entry.extend(fields);
                }
                if !named.identity.is_empty() {
                    entry.insert("identity".into(), json!(named.identity));
                }
                if let Some(types) = &named.amount_types {
                    entry.insert("amount_types".into(), json!(types));
                }
                Value::Object(entry)
            })
            .collect();
        let mut root = Map::new();
        root.insert("request".into(), BUSINESS_CHECKS_REQUEST.into());
        root.insert("checks".into(), Value::Array(checks));
        Value::Object(root).to_string()
    }
}

/// One generated check of the `kumosql/business-checks/v1` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GeneratedCheck {
    /// The request's id for the check.
    pub id: String,
    /// The check kind.
    pub kind: String,
    /// The rule in words. Names the request's tables and columns, never filter literals.
    pub description: String,
    /// The query. Zero rows means the rule holds; there is no trailing semicolon.
    pub sql: String,
    /// The output columns, in order.
    pub columns: Vec<String>,
    /// The query as a commented script ending in a semicolon.
    pub script: String,
    /// The check as a Dataform SQLX assertion. Text only: nothing is written. Absent when the
    /// text cannot be written as SQLX safely (see `assertion_error`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assertion: Option<GeneratedAssertion>,
    /// Why `assertion` is absent. Names the rule broken, never a value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assertion_error: Option<String>,
    /// For an `invoice_reconciliation` with `amount_types`: whether zero rows would mean that the
    /// totals are exactly equal, with what that rests on, or why not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_totals: Option<TotalsReading>,
    /// For a `period_calendar` with `fiscal_year_starts`: each year and its number of weeks (52
    /// or 53), as the dates give them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fiscal_years: Vec<FiscalYear>,
}

/// A Dataform assertion file for one generated check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GeneratedAssertion {
    /// The assertion name: `kumosql_` and the check id with every character other than a
    /// letter, digit or `_` written as `_`.
    pub name: String,
    /// `<name>.sqlx`, conventionally placed in `definitions/assertions/`.
    pub file_name: String,
    /// The file contents: a `config` block with `type: "assertion"`, then the query.
    pub source: String,
}

/// `kumosql_` and `id` with every character outside `[A-Za-z0-9_]` written as `_`.
fn assertion_name(id: &str) -> String {
    let tail: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("kumosql_{tail}")
}

/// The `kumosql/business-checks/v1` document body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BusinessChecksOutput {
    /// Always `false`: the queries were generated, not run.
    pub executed: bool,
    /// One entry per requested check, in request order.
    pub checks: Vec<GeneratedCheck>,
}

struct Generated {
    kind: String,
    description: String,
    sql: String,
    columns: Vec<String>,
    script: String,
}

impl Generated {
    fn from_typed(sql: BusinessCheckSql) -> Self {
        let script = sql.standalone();
        Generated::new(sql.kind, sql.description, sql.sql, sql.columns, script)
    }

    fn new(
        kind: String,
        description: String,
        sql: String,
        columns: Vec<String>,
        script: String,
    ) -> Self {
        Generated {
            kind,
            description,
            sql,
            columns,
            script,
        }
    }
}

enum Refusal {
    Typed(TypedCheckError),
    Relational(RelationalError),
}

impl Refusal {
    /// A message about structure only. The library messages are value-free except where they
    /// quote a column (a repeated column) or a relation (an unsupported binding).
    fn message(&self) -> String {
        match self {
            Refusal::Typed(e) => e.to_string(),
            Refusal::Relational(RelationalError::Invalid(FactError::DuplicateColumn {
                what,
                ..
            })) => format!("a column repeats in {what}"),
            Refusal::Relational(RelationalError::Invalid(e)) => format!("check is ill-formed: {e}"),
            Refusal::Relational(
                e @ (RelationalError::EmptyKey { .. }
                | RelationalError::KeyArity { .. }
                | RelationalError::EmptyBounds { .. }
                | RelationalError::VacuousBounds),
            ) => e.to_string(),
            Refusal::Relational(RelationalError::Unsupported(_)) => {
                "the check cannot be written as plain BigQuery SQL".into()
            }
            Refusal::Relational(_) => "the check is ill-formed".into(),
        }
    }
}

fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

fn at(index: usize, message: impl fmt::Display) -> CliError {
    bad_input(format!("checks[{index}]: {message}"))
}

// ================================================================================ reading

fn bounded(text: &str) -> Result<(), CliError> {
    crate::input::check_byte_limit(
        text.len() as u64,
        MAX_BUSINESS_CHECKS_BYTES as u64,
        ErrorKind::BadInput,
        || {
            format!(
                "the business checks request exceeds the {MAX_BUSINESS_CHECKS_BYTES}-byte limit"
            )
        },
    )
}

/// Read a request from a stream, at most one byte beyond the limit.
pub fn read_business_checks_json(reader: impl Read) -> Result<String, CliError> {
    crate::input::read_bounded_utf8(
        reader,
        MAX_BUSINESS_CHECKS_BYTES as u64,
        ErrorKind::BadInput,
        || "expected a UTF-8 business checks request".to_string(),
        || {
            format!(
                "the business checks request exceeds the {MAX_BUSINESS_CHECKS_BYTES}-byte limit"
            )
        },
    )
}

/// Accepts any JSON value and fails on a repeated key in any object.
struct UniqueKeys;

impl<'de> Deserialize<'de> for UniqueKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UniqueKeys)
    }
}

impl<'de> Visitor<'de> for UniqueKeys {
    type Value = UniqueKeys;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("JSON")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<UniqueKeys>()?.is_some() {}
        Ok(self)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let mut seen = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key) {
                return Err(de::Error::custom("duplicate key"));
            }
            map.next_value::<UniqueKeys>()?;
        }
        Ok(self)
    }
}

/// `Ok` when `input` uses only fields and forms that `canonical` (the parsed check written back
/// as JSON) has. On a mismatch, the path to the value whose form differs, or to the object
/// holding an unexpected field: it consists of schema field names and indexes only.
fn same_shape(input: &Value, canonical: &Value, path: &mut String) -> Result<(), String> {
    match (input, canonical) {
        (Value::Object(given), Value::Object(expected)) => {
            for (key, value) in given {
                match expected.get(key) {
                    Some(canonical) => {
                        let len = path.len();
                        path.push('.');
                        path.push_str(key);
                        same_shape(value, canonical, path)?;
                        path.truncate(len);
                    }
                    // A key side's filter is omitted when it keeps every row.
                    None if key == "filter" && *value == serde_json::json!({"op": "true"}) => {}
                    None => return Err(path.clone()),
                }
            }
            Ok(())
        }
        (Value::Array(given), Value::Array(expected)) if given.len() == expected.len() => {
            for (i, (value, canonical)) in given.iter().zip(expected).enumerate() {
                let len = path.len();
                path.push_str(&format!("[{i}]"));
                same_shape(value, canonical, path)?;
                path.truncate(len);
            }
            Ok(())
        }
        (Value::String(_), Value::String(_))
        | (Value::Number(_), Value::Number(_))
        | (Value::Bool(_), Value::Bool(_))
        | (Value::Null, Value::Null) => Ok(()),
        _ => Err(path.clone()),
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= MAX_CHECK_ID_CHARS
        && !id.chars().any(|c| c.is_control())
}

/// Parse and validate a v1 request without generating anything.
pub fn parse_business_checks_request(json: &str) -> Result<BusinessChecksRequest, CliError> {
    bounded(json)?;
    let json = json.strip_prefix('\u{feff}').unwrap_or(json);
    // serde_json's messages for these two can quote input; keep only the position.
    serde_json::from_str::<UniqueKeys>(json).map_err(|e| {
        bad_input(format!(
            "the business checks request is not one JSON value with unique keys (line {}, column {})",
            e.line(),
            e.column()
        ))
    })?;
    let root: Value = serde_json::from_str(json)
        .map_err(|_| bad_input("the business checks request is not valid JSON"))?;
    let Value::Object(mut root) = root else {
        return Err(bad_input(
            "expected a JSON object with \"request\" and \"checks\"",
        ));
    };
    if root.keys().any(|k| k != "request" && k != "checks") {
        return Err(bad_input(
            "the request has a field other than \"request\" and \"checks\"",
        ));
    }
    if root.get("request").and_then(Value::as_str) != Some(BUSINESS_CHECKS_REQUEST) {
        return Err(bad_input(format!(
            "\"request\" must be \"{BUSINESS_CHECKS_REQUEST}\""
        )));
    }
    let Some(Value::Array(entries)) = root.remove("checks") else {
        return Err(bad_input("\"checks\" must be an array of checks"));
    };
    if entries.is_empty() {
        return Err(bad_input("\"checks\" must name at least one check"));
    }
    if entries.len() > MAX_BUSINESS_CHECKS {
        return Err(bad_input(format!(
            "\"checks\" lists more than {MAX_BUSINESS_CHECKS} checks"
        )));
    }
    let mut ids = BTreeSet::new();
    let mut checks = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        checks.push(parse_entry(index, entry, &mut ids)?);
    }
    Ok(BusinessChecksRequest { checks })
}

fn parse_entry(
    index: usize,
    entry: Value,
    ids: &mut BTreeSet<String>,
) -> Result<NamedCheck, CliError> {
    let Value::Object(mut fields) = entry else {
        return Err(at(index, "expected an object"));
    };
    let id = match fields.remove("id") {
        Some(Value::String(id)) if valid_id(&id) => id,
        _ => {
            return Err(at(
                index,
                format!(
                    "\"id\" must be a non-empty string of at most {MAX_CHECK_ID_CHARS} characters without control characters"
                ),
            ))
        }
    };
    if !ids.insert(id.clone()) {
        return Err(at(index, "\"id\" repeats an earlier check's id"));
    }
    let identity = match fields.remove("identity") {
        None => Vec::new(),
        Some(value) => serde_json::from_value::<Vec<String>>(value)
            .ok()
            .filter(|columns| !columns.is_empty() && columns.iter().all(|c| !c.trim().is_empty()))
            .ok_or_else(|| at(index, "\"identity\" must be an array of column names"))?,
    };
    let amount_types = fields
        .remove("amount_types")
        .map(|value| {
            value
                .is_object()
                .then(|| serde_json::from_value::<AmountTypes>(value).ok())
                .flatten()
                .ok_or_else(|| {
                    at(
                        index,
                        "\"amount_types\" must give \"headers\" and \"lines\", each int64, numeric, bignumeric or float64",
                    )
                })
        })
        .transpose()?;
    let kinds = BUSINESS_CHECK_KINDS.join(", ");
    let Some(kind) = fields
        .get("check")
        .and_then(Value::as_str)
        .and_then(|k| BUSINESS_CHECK_KINDS.into_iter().find(|known| *known == k))
    else {
        return Err(at(index, format!("\"check\" must be one of {kinds}")));
    };
    let input = Value::Object(fields);
    let check: BusinessCheck = serde_json::from_value(input.clone()).map_err(|e| {
        // A missing field is named by the schema; other serde messages can quote values.
        let text = e.to_string();
        match text.strip_prefix("missing field ") {
            Some(field) if !text.contains(',') => {
                at(index, format!("the {kind} check is missing field {field}"))
            }
            _ => at(
                index,
                format!("the {kind} check has a field of the wrong type or an invalid value"),
            ),
        }
    })?;
    let canonical = serde_json::to_value(&check)
        .map_err(|_| CliError::internal("a parsed check could not be written back as JSON"))?;
    let mut path = String::new();
    same_shape(&input, &canonical, &mut path).map_err(|path| {
        at(
            index,
            format!(
                "unexpected field, or an array in place of an object, in the {kind} check{}",
                if path.is_empty() {
                    String::new()
                } else {
                    format!(" at {}", &path[1..])
                }
            ),
        )
    })?;
    let named = NamedCheck {
        id,
        check,
        identity,
        amount_types,
    };
    named.options_fit().map_err(|message| at(index, message))?;
    Ok(named)
}

// ================================================================================ generating

/// Generate every check of `request`, in order. The ids must be valid and unique.
pub fn generate_business_checks(
    request: &BusinessChecksRequest,
) -> Result<Envelope<BusinessChecksOutput>, CliError> {
    if request.checks.is_empty() {
        return Err(bad_input("\"checks\" must name at least one check"));
    }
    if request.checks.len() > MAX_BUSINESS_CHECKS {
        return Err(bad_input(format!(
            "\"checks\" lists more than {MAX_BUSINESS_CHECKS} checks"
        )));
    }
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut checks = Vec::with_capacity(request.checks.len());
    for (index, named) in request.checks.iter().enumerate() {
        if !valid_id(&named.id) {
            return Err(at(
                index,
                format!(
                    "\"id\" must be a non-empty string of at most {MAX_CHECK_ID_CHARS} characters without control characters"
                ),
            ));
        }
        if !ids.insert(named.id.as_str()) {
            return Err(at(index, "\"id\" repeats an earlier check's id"));
        }
        named.options_fit().map_err(|message| at(index, message))?;
        let refused = |refusal: Refusal| at(index, refusal.message());
        let generated = named.check.generate(&named.identity).map_err(refused)?;
        let exact_totals = match (&named.check, named.amount_types) {
            (BusinessCheck::InvoiceReconciliation(c), Some(types)) => Some(
                c.exact_totals(types.headers, types.lines)
                    .map_err(|e| refused(Refusal::Typed(e)))?,
            ),
            _ => None,
        };
        let fiscal_years = match &named.check {
            BusinessCheck::PeriodCalendar(c) => c
                .calendar
                .fiscal_years()
                .map_err(|e| refused(Refusal::Typed(e)))?,
            _ => Vec::new(),
        };
        let name = assertion_name(&named.id);
        const CLASH: &str =
            "\"id\" gives the same Dataform assertion name as an earlier check's id";
        let clash = !names.insert(name.clone());
        let calendar = matches!(
            named.check,
            BusinessCheck::PeriodCalendar(_) | BusinessCheck::CalendarIntegrity(_)
        );
        if clash && calendar {
            return Err(at(index, CLASH));
        }
        let typed = BusinessCheckSql {
            kind: generated.kind.clone(),
            description: generated.description.clone(),
            sql: generated.sql.clone(),
            columns: generated.columns.clone(),
        };
        let (assertion, assertion_error) = match typed.dataform_assertion(&name) {
            // the plain query is still good, so only the assertion is left out
            _ if clash => (None, Some(CLASH.to_string())),
            Ok(file) => {
                let file = GeneratedAssertion {
                    name: file.name,
                    file_name: file.file_name,
                    source: file.source,
                };
                (Some(file), None)
            }
            Err(e) => (None, Some(e.to_string())),
        };
        checks.push(GeneratedCheck {
            id: named.id.clone(),
            kind: generated.kind,
            description: generated.description,
            sql: generated.sql,
            columns: generated.columns,
            script: generated.script,
            assertion,
            assertion_error,
            exact_totals,
            fiscal_years,
        });
    }
    Ok(Envelope::new(
        Command::BusinessChecks,
        BusinessChecksOutput {
            executed: false,
            checks,
        },
    ))
}

/// `kumosql business-checks -`: generate the checks of a v1 request given as JSON text.
pub fn business_checks_json(json: &str) -> Result<Envelope<BusinessChecksOutput>, CliError> {
    generate_business_checks(&parse_business_checks_request(json)?)
}

/// `kumosql business-checks <request>`: generate the checks of a v1 request file.
pub fn business_checks(request: &Path) -> Result<Envelope<BusinessChecksOutput>, CliError> {
    require_file(request, "request file")?;
    let file = kumosql_pipeline::fs_paths::open_file(request).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!("the request file {} cannot be read", display_name(request)),
        )
    })?;
    let text = read_business_checks_json(file)?;
    business_checks_json(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_accepts_omitted_defaults_and_rejects_extras() {
        let canonical = serde_json::json!({"a": {"b": [1, 2]}, "c": null});
        let shape = |input: Value| same_shape(&input, &canonical, &mut String::new());
        assert!(shape(serde_json::json!({"a": {}})).is_ok());
        assert_eq!(shape(serde_json::json!({"a": {"x": 1}})), Err(".a".into()));
        assert_eq!(shape(serde_json::json!({"a": [1]})), Err(".a".into()));
        assert_eq!(
            shape(serde_json::json!({"a": {"b": [1, "2"]}})),
            Err(".a.b[1]".into())
        );
    }

    #[test]
    fn duplicate_keys_are_found_at_any_depth() {
        assert!(serde_json::from_str::<UniqueKeys>(r#"{"a": [{"b": 1, "c": 2}]}"#).is_ok());
        assert!(serde_json::from_str::<UniqueKeys>(r#"{"a": [{"b": 1, "b": 2}]}"#).is_err());
        assert!(serde_json::from_str::<UniqueKeys>(r#"{"a": 1} x"#).is_err());
    }
}
