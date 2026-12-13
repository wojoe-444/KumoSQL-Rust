//! The caller has matched the prefix through the execution POST.
//! Require the complete remaining block and the two decoding helpers.
use super::{check, function, slot, text, Result};
use quote::quote;
use syn::{Block, File, Item};

pub(super) fn project(file: &File, actual: Block) -> Result<()> {
    let mut constants = file.items.iter().filter_map(|i| match i {
        Item::Const(c) if c.ident == "POLL_TIMEOUT_MS" => Some(c),
        _ => None,
    });
    let c = constants.next().ok_or("missing poll timeout")?;
    let syn::Expr::Lit(e) = &*c.expr else {
        return Err("expected timeout literal".into());
    };
    let syn::Lit::Str(t) = &e.lit else {
        return Err("expected poll timeout string".into());
    };
    let ms = t.value();
    check(
        !ms.is_empty()
            && ms.bytes().all(|b| b.is_ascii_digit())
            && constants.next().is_none()
            && text(c) == text(quote!(const POLL_TIMEOUT_MS: &str = #t;)),
        "poll timeout",
    )?;

    let field = function(
        file,
        "Field",
        "from_api",
        &text(quote!(fn from_api(raw: &Value) -> Self)),
    )?;
    let expected: Block = syn::parse_quote!({
        let text = |key: &str| raw.get(key).and_then(Value::as_str).unwrap_or("");
        let mode = text("mode");
        Self {
            name: text("name").to_string(),
            field_type: normalize_type(text("type")),
            mode: if mode.is_empty() { "NULLABLE" } else { mode }.to_string(),
            fields: raw
                .get("fields")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(Field::from_api).collect())
                .unwrap_or_default(),
        }
    });
    check(text(field) == text(expected), "page schema")?;
    let cells = function(
        file,
        "",
        "cell_text",
        &text(quote!(fn cell_text(value: Option<&Value>) -> Option<String>)),
    )?;
    let (null_src, null) = slot(
        &cells,
        quote!(None),
        quote!(Some(String::new())),
        "none",
        "some \"\"",
    );
    let expected: Block = syn::parse_quote!({
        match value? {
            Value::Null => #null_src,
            Value::String(text) => Some(text.clone()),
            other => Some(other.to_string()),
        }
    });
    check(text(cells) == text(expected), "page cell")?;
    let (default_src, default) = slot(
        &actual,
        quote!(.get("jobComplete")
        .and_then(Value::as_bool)
        .unwrap_or(true)),
        quote!(.get("jobComplete").and_then(Value::as_bool).unwrap_or(false)),
        "true",
        "false",
    );
    let (time_src, time) = slot(
        &actual,
        quote!(started.elapsed() >= options.timeout),
        quote!(started.elapsed() > options.timeout),
        "≥",
        ">",
    );
    let (fallback_src, fallback) = slot(
        &actual,
        quote!(plan.schema.iter().map(|field| field.name.clone()).collect()),
        quote!(plan
            .schema
            .iter()
            .skip(1)
            .map(|field| field.name.clone())
            .collect()),
        "names (query plan)",
        "(names (query plan)).drop 1",
    );
    let (cache_src, cache) = slot(
        &actual,
        quote!(.get("cacheHit")
        .and_then(Value::as_bool)
        .unwrap_or(false)),
        quote!(.get("cacheHit").and_then(Value::as_bool).unwrap_or(true)),
        "false",
        "true",
    );
    let (width_src, width) = slot(
        &actual,
        quote!(0..columns.len()),
        quote!(0..columns.len() + 1),
        "width",
        "width + 1",
    );
    let (append_src, append) = slot(
        &actual,
        quote!(rows.push(values);),
        quote!(rows.insert(0, values);),
        "acc ++ [x]",
        "x :: acc",
    );
    let (over_src, over) = slot(
        &actual,
        quote!(rows.len() > options.max_rows),
        quote!(rows.len() >= options.max_rows),
        ">",
        "≥",
    );
    let (token_src, token) = slot(
        &actual,
        quote!(|token| !token.is_empty()),
        quote!(|token| token.is_empty()),
        "t != \"\"",
        "t == \"\"",
    );
    let (billing_src, billing) = slot(
        &actual,
        quote!(bytes_billed.or_else(|| parse_count(payload.get("totalBytesBilled")))),
        quote!(parse_count(payload.get("totalBytesBilled")).or(bytes_billed)),
        "acc.billed.or (billed f)",
        "(billed f).or acc.billed",
    );
    let expected: Block = syn::parse_quote!({
        if response.is_error() {
            return Err(api_error(&response));
        }
        let mut payload = response.body;
        let job_id = payload
            .pointer("/jobReference/jobId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let job_location = payload
            .pointer("/jobReference/location")
            .and_then(Value::as_str)
            .map(str::to_string);
        let fetch = |params: &[(&str, &str)]| -> Result<Value, BqError> {
            let id = job_id.as_deref().ok_or_else(|| {
                BqError::InvalidInput("BigQuery did not say which job ran the query".to_string())
            })?;
            let mut query: Vec<(&str, &str)> = params.to_vec();
            if let Some(location) = job_location.as_deref() {
                query.push(("location", location));
            }
            let url = format!(
                "{base}/queries/{}?{}",
                quote_segment(id),
                encode_query(&query)
            );
            let page = transport.get_json(&url, &headers)?;
            if page.is_error() {
                return Err(api_error(&page));
            }
            Ok(page.body)
        };

        let started = Instant::now();
        while !payload
            #default_src
        {
            if #time_src {
                return Err(BqError::Timeout);
            }
            payload = fetch(&[("timeoutMs", POLL_TIMEOUT_MS)])?;
        }

        let mut columns: Vec<String> = payload
            .pointer("/schema/fields")
            .and_then(Value::as_array)
            .map(|fields| {
                fields
                    .iter()
                    .map(|field| {
                        field
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string()
                    })
                    .collect()
            })
            .unwrap_or_default();
        if columns.is_empty() {
            columns = #fallback_src;
        }
        let mut bytes_billed = parse_count(payload.get("totalBytesBilled"));
        let cache_hit = payload
            #cache_src;
        let page_size_text = page_size.to_string();
        let mut rows = Vec::new();
        loop {
            for row in payload
                .get("rows")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let cells = row.get("f").and_then(Value::as_array);
                let values = (#width_src)
                    .map(|index| {
                        cell_text(
                            cells
                                .and_then(|cells| cells.get(index))
                                .and_then(|cell| cell.get("v")),
                        )
                    })
                    .collect();
                #append_src
                if #over_src {
                    return Err(BqError::TooManyRows(options.max_rows));
                }
            }
            let Some(page_token) = payload
                .get("pageToken")
                .and_then(Value::as_str)
                .filter(#token_src)
                .map(str::to_string)
            else {
                break;
            };
            payload = fetch(&[
                ("pageToken", page_token.as_str()),
                ("maxResults", page_size_text.as_str()),
            ])?;
            bytes_billed = #billing_src;
        }
        Ok(QueryRun {
            columns,
            rows,
            estimated_bytes: plan.total_bytes_processed,
            bytes_billed,
            cache_hit,
            job_id,
            location: job_location,
        })
    });
    check(text(actual) == text(expected), "bounded page loop")?;
    println!(
        r#"import PageInput

/- Generated by --pages from the continuation of run_bounded_query.
   Requests precede URL encoding. Non-string, non-null cells use render. -/
namespace Pages
open Bounded

def cell (render : Render) : Option Json → Option String
  | none => none
  | some .null => {null}
  | some (.str s) => some s
  | some v => some (render v)

def decode (render : Render) (width : Nat) (row : Json) : Row :=
  let cells := array (field row "f")
  (List.range ({width})).map fun n =>
    cell render (cells[n]?.bind (field · "v"))

def names (body : Json) : List String :=
  (array (sub body "schema" "fields")).map (fun f => (string (field f "name")).getD "")

def columns (plan : Reply) (body : Json) :=
  let cols := names body
  if cols.isEmpty then {fallback} else cols

def job (i : Input) (v : Json) : Job :=
  ⟨i.project,string (sub v "jobReference" "jobId"),string (sub v "jobReference" "location")⟩

def fetch (j : Job) (q : Request) (next : Log α) : Log α :=
  if j.id.isSome then ⟨(j,q) :: next.gets,next.outcome⟩ else ⟨[],.failed⟩

def complete (f : Frame) := (boolean (field f.reply.body "jobComplete")).getD {default}

def poll (j : Job) (limit : Nat) : List Frame → Log (Frame × List Frame)
  | [] => ⟨[],.failed⟩
  | f :: rest =>
    if failed f.reply then ⟨[],.failed⟩
    else if complete f then ⟨[],.ok (f,rest)⟩
    else if f.elapsed {time} limit then ⟨[],.timeout⟩
    else fetch j (.poll "{ms}") (poll j limit rest)

def push (limit : Nat) (acc : Rows) : Rows → Option Rows
  | [] => some acc
  | x :: xs =>
    let next := {append}
    if next.length {over} limit then none else push limit next xs

def batch (render : Render) (width : Nat) (f : Frame) : Rows :=
  (array (field f.reply.body "rows")).map (decode render width)

def more (f : Frame) :=
  (string (field f.reply.body "pageToken")).filter (fun t => {token})

def billed (f : Frame) := count (field f.reply.body "totalBytesBilled")

def pages (render : Render) (j : Job) (limit width : Nat) (acc : Data) :
    List Frame → Log Data
  | [] => ⟨[],.failed⟩
  | f :: rest =>
    if failed f.reply then ⟨[],.failed⟩
    else
      let bill := {billing}
      match push limit acc.rows (batch render width f) with
      | none => ⟨[],.overflow⟩
      | some rs =>
        match more f with
        | none => ⟨[],.ok ⟨rs,bill⟩⟩
        | some t =>
          fetch j (.page t (toString (min (limit + 1) 10000)))
            (pages render j limit width ⟨rs,bill⟩ rest)

def finish (render : Render) (i : Input) (plan : Reply) (j : Job)
    (p : Frame × List Frame) : Log Run :=
  let cols := columns plan p.1.reply.body
  let cache := (boolean (field p.1.reply.body "cacheHit")).getD {cache}
  (pages render j i.rows cols.length ⟨[],none⟩ (p.1 :: p.2)).map fun data =>
    ⟨j,cols,data,estimate plan,cache⟩

def run (render : Render) (i : Input) (e : Env) (limit : Nat) (frames : List Frame) : Log Run :=
  if trace i e == [plan i,execute i] then
    match e.reply,frames with
    | some r, f :: rest =>
      let j := job i f.reply.body
      (poll j limit (f :: rest)).bind (finish render i r j)
    | _,_ => ⟨[],.failed⟩
  else ⟨[],.failed⟩

end Pages"#
    );
    Ok(())
}
