//! Project the source prefix through jobs.query. Match complete supported
//! helper bodies and every statement up to the execution call. The
//! --pages projection additionally checks the entire polling and paging suffix.
use super::{check, function, text, Result};
use proc_macro2::TokenStream;
use quote::quote;
use std::fs;
use syn::{Block, Item};

/// Choose syntax and its translation together. This lookup alone never
/// accepts a body. The caller rebuilds the entire pattern with the selected
/// syntax and requires exact token equality, including the slot's position.
fn slot(
    block: &Block,
    a: TokenStream,
    b: TokenStream,
    x: &'static str,
    y: &'static str,
) -> (TokenStream, &'static str) {
    // syn prints closure bars differently from quote!. Normalize
    // expressions through the same parser. JSON members are macro tokens.
    let needle = syn::parse2::<syn::Expr>(b.clone())
        .map(text)
        .unwrap_or_else(|_| text(&b));
    if text(block).contains(&needle) {
        (b, y)
    } else {
        (a, x)
    }
}

mod pages;

pub fn run(with_pages: bool) -> Result<()> {
    let file = syn::parse_file(&fs::read_to_string("crates/kumosql-bq/src/dryrun.rs")?)?;
    let transport = syn::parse_file(&fs::read_to_string("crates/kumosql-bq/src/transport.rs")?)?;
    let mut constants = file.items.iter().filter_map(|i| match i {
        Item::Const(c) if c.ident == "PAGE_SIZE" => Some(c),
        _ => None,
    });
    check(
        constants.next().is_some_and(|c| {
            text(c)
                == text(quote!(
                    const PAGE_SIZE: usize = 10_000;
                ))
        }) && constants.next().is_none(),
        "page size",
    )?;

    let actual = function(
        &transport,
        "HttpResponse",
        "is_error",
        &text(quote!(fn is_error(&self) -> bool)),
    )?;
    let (status_src, status) = slot(
        &actual,
        quote!(self.status >= 400),
        quote!(self.status > 400),
        "≥",
        ">",
    );
    let (error_src, error) = slot(
        &actual,
        quote!(self.body.get("error").is_some()),
        quote!(self.body.get("error").is_none()),
        "isSome",
        "isNone",
    );
    let expected: Block = syn::parse_quote!({
        #status_src || #error_src
    });
    check(text(&actual) == text(expected), "bounded is_error")?;

    let actual = function(
        &file,
        "",
        "parse_count",
        &text(quote!(fn parse_count(value: Option<&Value>) -> Option<u64>)),
    )?;
    let (trim_src, trim) = slot(
        &actual,
        quote!(text.trim().parse().ok()),
        quote!(text.parse().ok()),
        "trim s",
        "s",
    );
    let expected: Block = syn::parse_quote!({
        match value? {
            Value::String(text) => #trim_src,
            Value::Number(number) => number.as_u64(),
            _ => None,
        }
    });
    check(text(&actual) == text(expected), "bounded parse_count")?;

    let actual = function(
        &file,
        "DryRunResult",
        "from_response",
        &text(quote!(fn from_response(response: &HttpResponse) -> Self)),
    )?;
    let (first_src, first) = slot(
        &actual,
        quote!(parse_count(statistics.get("totalBytesProcessed"))
            .or_else(|| parse_count(query_stats.get("totalBytesProcessed")))),
        quote!(parse_count(query_stats.get("totalBytesProcessed"))
            .or_else(|| parse_count(statistics.get("totalBytesProcessed")))),
        "stats",
        "query",
    );
    let expected: Block = syn::parse_quote!({
        let payload = &response.body;
        if response.is_error() {
            let error = payload
                .get("error")
                .filter(|e| e.is_object())
                .cloned()
                .unwrap_or(json!({}));
            let first = error
                .get("errors")
                .and_then(Value::as_array)
                .and_then(|errors| errors.first())
                .cloned()
                .unwrap_or(json!({}));
            let text = |value: &Value, key: &str| {
                value
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            return Self {
                ok: false,
                schema: Vec::new(),
                total_bytes_processed: None,
                referenced_tables: Vec::new(),
                error_reason: text(&first, "reason").or_else(|| text(&error, "status")),
                error_message: Some(
                    text(&error, "message")
                        .or_else(|| text(&first, "message"))
                        .unwrap_or_else(|| format!("HTTP {}", response.status)),
                ),
                error_location: text(&first, "location"),
                schema_observed: true,
                statement_type: None,
                bytes_accuracy: None,
                http_status: Some(response.status),
            };
        }
        let statistics = payload.get("statistics").cloned().unwrap_or(json!({}));
        let query_stats = statistics.get("query").cloned().unwrap_or(json!({}));
        let fields = query_stats
            .get("schema")
            .and_then(|schema| schema.get("fields"))
            .and_then(Value::as_array);
        let tables = query_stats
            .get("referencedTables")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|table| {
                        ["projectId", "datasetId", "tableId"]
                            .iter()
                            .filter_map(|key| {
                                table
                                    .get(*key)
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                            })
                            .collect::<Vec<_>>()
                            .join(".")
                    })
                    .collect()
            })
            .unwrap_or_default();
        let processed = #first_src;
        Self {
            ok: true,
            schema: fields
                .map(|items| items.iter().map(Field::from_api).collect())
                .unwrap_or_default(),
            total_bytes_processed: processed,
            referenced_tables: tables,
            error_reason: None,
            error_message: None,
            error_location: None,
            schema_observed: fields.is_some(),
            statement_type: query_stats
                .get("statementType")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            bytes_accuracy: query_stats
                .get("totalBytesProcessedAccuracy")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            http_status: None,
        }
    });
    check(text(&actual) == text(expected), "bounded from_response")?;
    let second = if first == "stats" { "query" } else { "stats" };

    let actual = function(
        &file,
        "",
        "project_base",
        &text(quote!(fn project_base(project: &str) -> Result<String, BqError>)),
    )?;
    let expected: Block = syn::parse_quote!({
        if project.trim().is_empty() {
            return Err(BqError::BillingProjectRequired);
        }
        Ok(format!(
            "{BIGQUERY_API}/projects/{}",
            quote_segment(project)
        ))
    });
    check(text(&actual) == text(expected), "bounded project_base")?;

    let actual = function(
        &file,
        "",
        "bearer",
        &text(
            quote!(fn bearer<T: TokenProvider + ?Sized>(token: &T) -> Result<Vec<(String, String)>, BqError>),
        ),
    )?;
    let expected: Block = syn::parse_quote!({
        Ok(vec![
            (
                "Authorization".to_string(),
                format!("Bearer {}", token.token()?),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
        ])
    });
    check(text(&actual) == text(expected), "bounded bearer")?;

    let actual = function(
        &file,
        "",
        "dry_run",
        &text(quote!(fn dry_run<T: TokenProvider + ?Sized>(
            sql: &str,
            project: &str,
            location: Option<&str>,
            transport: &dyn BqTransport,
            token: &T,
        ) -> Result<DryRunResult, BqError>)),
    )?;
    let (dry_src, dry) = slot(
        &actual,
        quote!("dryRun": true),
        quote!("dryRun": false),
        "true",
        "false",
    );
    let expected: Block = syn::parse_quote!({
        let url = format!("{}/jobs", project_base(project)?);
        let mut body = json!({
            "configuration": {
                #dry_src,
                "query": {"query": sql, "useLegacySql": false},
            }
        });
        if let Some(location) = location.map(str::trim).filter(|l| !l.is_empty()) {
            body["jobReference"] = json!({"location": location});
        }
        let headers = bearer(token)?;
        let response = transport.post_json(&url, &headers, &body)?;
        Ok(DryRunResult::from_response(&response))
    });
    check(text(&actual) == text(expected), "bounded dry_run")?;

    let actual = function(
        &file,
        "",
        "valid_label",
        &text(quote!(fn valid_label(label: &str) -> bool)),
    )?;
    let (limit_src, limit) = slot(
        &actual,
        quote!(label.chars().count() <= 63),
        quote!(label.chars().count() <= 64),
        "63",
        "64",
    );
    let expected: Block = syn::parse_quote!({
        !label.is_empty()
            && #limit_src
            && label
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    });
    check(text(&actual) == text(expected), "bounded valid_label")?;

    let mut actual = function(
        &file,
        "",
        "run_bounded_query",
        &text(quote!(fn run_bounded_query<T: TokenProvider + ?Sized>(
            sql: &str,
            project: &str,
            location: Option<&str>,
            transport: &dyn BqTransport,
            token: &T,
            options: &BoundedQueryOptions,
        ) -> Result<QueryRun, BqError>)),
    )?;
    let (zero_src, zero) = slot(
        &actual,
        quote!(options.byte_cap == 0),
        quote!(options.byte_cap == 1),
        "0",
        "1",
    );
    let (reject_src, reject) = slot(
        &actual,
        quote!(!plan.ok),
        quote!(plan.ok == true),
        "failed r",
        "!failed r",
    );
    let (select_src, select) = slot(
        &actual,
        quote!(*kind != "SELECT"),
        quote!(*kind != "SCRIPT"),
        "SELECT",
        "SCRIPT",
    );
    let (over_src, over) = slot(
        &actual,
        quote!(*estimate > options.byte_cap),
        quote!(*estimate >= options.byte_cap),
        ">",
        "≥",
    );
    let (legacy_src, legacy) = slot(
        &actual,
        quote!("useLegacySql": false),
        quote!("useLegacySql": true),
        "false",
        "true",
    );
    let (billing_src, billing) = slot(
        &actual,
        quote!(options.byte_cap.to_string()),
        quote!(options.max_rows.to_string()),
        "cap",
        "rows",
    );
    let expected: Block = syn::parse_quote!({
        validate_readonly_query(sql)?;
        if #zero_src {
            return Err(BqError::InvalidInput(
                "the byte cap must be at least 1 byte".to_string(),
            ));
        }
        if options.max_rows == 0 {
            return Err(BqError::InvalidInput(
                "max_rows must be at least 1".to_string(),
            ));
        }
        if !valid_label(&options.label) {
            return Err(BqError::InvalidInput(
                "the job label must be 1-63 lowercase letters, digits, '_' or '-'".to_string(),
            ));
        }
        let base = project_base(project)?;

        let plan = dry_run(sql, project, location, transport, token)?;
        if #reject_src {
            return Err(BqError::Rejected(plan.error_message.unwrap_or_default()));
        }
        if let Some(kind) = plan
            .statement_type
            .as_deref()
            .filter(|kind| #select_src)
        {
            return Err(BqError::InvalidInput(format!(
                "BigQuery reads this as a {kind} statement; only SELECT queries are run"
            )));
        }
        if let Some(estimated) = plan
            .total_bytes_processed
            .filter(|estimate| #over_src)
        {
            return Err(BqError::OverCap {
                estimated,
                cap: options.byte_cap,
            });
        }

        let page_size = options.max_rows.saturating_add(1).min(PAGE_SIZE);
        let mut body = json!({
            "query": sql,
            #legacy_src,
            "useQueryCache": options.use_query_cache,
            "maximumBytesBilled": #billing_src,
            "maxResults": page_size,
            "timeoutMs": 30_000,
            "labels": {"kumosql": options.label},
        });
        if let Some(location) = location.map(str::trim).filter(|l| !l.is_empty()) {
            body["location"] = json!(location);
        }
        let headers = bearer(token)?;
        let response = transport.post_json(&format!("{base}/queries"), &headers, &body)?;
    });
    // The last matched statement is the execution POST. Keep the entire
    // prefix, even when the continuation after that call changes.
    let suffix = actual
        .stmts
        .split_off(expected.stmts.len().min(actual.stmts.len()));
    check(text(&actual) == text(expected), "bounded run_bounded_query")?;
    if with_pages {
        return pages::project(
            &file,
            Block {
                stmts: suffix,
                ..actual
            },
        );
    }
    println!(
        r#"import BoundedInput

/- Generated from kumosql-bq by --bounded. This trace ends at the
   first execution POST. A missing reply stops it after jobs.insert. -/
namespace Bounded

def count : Option Json → Option Nat
  | some (.str s) => decimal ({trim})
  | some (.uint n) => some n
  | _ => none

def failed (r : Reply) : Bool :=
  decide (r.status {status} 400) || (field r.body "error").{error}

def stats (r : Reply) := (field r.body "statistics").getD (.obj [])
def query (r : Reply) := (field (stats r) "query").getD (.obj [])

def estimate (r : Reply) : Option Nat :=
  (count (field ({first} r) "totalBytesProcessed")).orElse
    (fun _ => count (field ({second} r) "totalBytesProcessed"))

def kind (r : Reply) : Option String :=
  match field (query r) "statementType" with
  | some (.str s) => if s == "" then none else some s
  | _ => none

def permitted (r : Reply) (cap : Nat) : Bool :=
  !({reject}) && !((kind r).any (· != "{select}")) &&
    !((estimate r).any (fun n => decide (n {over} cap)))

def localChecks (i : Input) : Bool :=
  WarehouseText.validateDefault i.sql && !(i.cap == {zero}) && !(i.rows == 0) &&
  !(i.label == "") && decide (i.label.length ≤ {limit}) &&
  i.label.toList.all (fun c => c.isLower || c.isDigit || c == '_' || c == '-') &&
  !(trim i.project == "")

def plan (i : Input) : Post :=
  .jobs i.project i.sql (region i.location) {dry} false

def execute (i : Input) : Post :=
  .queries i.project i.sql (region i.location) {legacy} i.cache
    (toString i.{billing}) (min (i.rows + 1) 10000) 30000 i.label

def trace (i : Input) (e : Env) : List Post :=
  if localChecks i && e.firstToken then
    plan i :: (match e.reply with
      | some r => if permitted r i.cap && e.secondToken then [execute i] else []
      | none => [])
  else []

end Bounded"#
    );
    Ok(())
}
