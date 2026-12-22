//! Offline host protocol. Only operations on inline text are representable here.
//! Never deserialize the broader API's file and tool requests from this boundary.

use serde::Deserialize;
use serde_json::{json, Value};

pub const MAX_REQUEST_BYTES: usize = 1_048_576;
pub const REQUEST_SCHEMA: &str = include_str!("../request.schema.json");
pub const RESPONSE_SCHEMA: &str = include_str!("../response.schema.json");

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Capabilities {},
    Analyze {
        sql: String,
    },
    Format {
        sql: String,
    },
    #[cfg(feature = "native")]
    Check {
        sql: String,
    },
    #[cfg(feature = "native")]
    Lineage {
        sql: String,
    },
    #[cfg(feature = "native")]
    Prove {
        left: String,
        right: String,
    },
    #[cfg(feature = "native")]
    Fix {
        sql: String,
        #[serde(default)]
        rules: Vec<String>,
        #[serde(default)]
        unique_keys: std::collections::BTreeMap<String, Vec<Vec<String>>>,
        schema_text: Option<String>,
    },
    #[cfg(feature = "native")]
    Rewrite {
        sql: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    operation: Operation,
}

fn error(code: &str) -> Value {
    json!({"version":1,"status":"error","code":code})
}

fn success(report: Value) -> Value {
    json!({"version":1,"status":"ok","report":report})
}

pub fn capabilities() -> &'static [&'static str] {
    #[cfg(feature = "native")]
    {
        &[
            "capabilities",
            "analyze",
            "format",
            "check",
            "lineage",
            "prove",
            "rewrite",
            "fix",
        ]
    }
    #[cfg(not(feature = "native"))]
    {
        &["capabilities", "analyze", "format"]
    }
}

/// The response for a request longer than [`MAX_REQUEST_BYTES`]. Hosts that see only a
/// length (such as the C ABI) return it without reading the bytes, as [`dispatch`] would.
pub fn too_large() -> Value {
    error("too_large")
}

/// Decode a single bounded request. Errors contain codes only, never the input.
pub fn dispatch(input: &[u8]) -> Value {
    dispatch_until(input, || false)
}

/// Check the host's cancellation signal before work and before returning a result.
/// This boundary discards obsolete output. It does not interrupt an engine mid-call.
pub fn dispatch_until(input: &[u8], cancelled: impl Fn() -> bool) -> Value {
    if cancelled() {
        return error("cancelled");
    }
    let result = decode(input);
    if cancelled() {
        error("cancelled")
    } else {
        result
    }
}

fn decode(input: &[u8]) -> Value {
    if input.len() > MAX_REQUEST_BYTES {
        return too_large();
    }
    let Ok(value) = serde_json::from_slice::<Value>(input) else {
        return error("invalid_request");
    };
    match value.get("version").and_then(Value::as_u64) {
        None => return error("invalid_request"),
        Some(1) => (),
        _ => return error("unsupported_version"),
    }
    if let Some(op) = value["operation"]["op"].as_str() {
        if !capabilities().contains(&op) {
            return error("unsupported");
        }
    }
    // Decode the original text so duplicate keys cannot override an operation or version.
    let Ok(Request {
        version: 1,
        operation,
    }) = serde_json::from_slice(input)
    else {
        return error("invalid_request");
    };
    // Standalone parsing and formatting can exhaust a foreign host's small thread stack.
    // Native requests routed through kumosql-api already get a dedicated worker there.
    #[cfg(not(target_arch = "wasm32"))]
    if matches!(
        operation,
        Operation::Analyze { .. } | Operation::Format { .. }
    ) {
        return std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(move || execute(operation))
            .ok()
            .and_then(|worker| worker.join().ok())
            .unwrap_or_else(|| error("internal"));
    }
    std::panic::catch_unwind(|| execute(operation)).unwrap_or_else(|_| error("internal"))
}

fn execute(op: Operation) -> Value {
    match op {
        Operation::Capabilities {} => {
            success(json!({"operations":capabilities(),"max_bytes":MAX_REQUEST_BYTES}))
        }
        Operation::Analyze { sql } => match kumosql_sql::complexity(&sql) {
            Ok(score) => success(json!({"complexity":score.to_json()})),
            Err(_) => error("invalid_sql"),
        },
        Operation::Format { sql } => {
            match kumosql_sql::formatting::format_statements(&sql, &Default::default()) {
                Ok((out, 0)) => success(json!({"changed":sql != out, "sql":out})),
                _ => error("invalid_sql"),
            }
        }
        #[cfg(feature = "native")]
        other => native(other),
    }
}

#[cfg(feature = "native")]
fn native(op: Operation) -> Value {
    use kumosql_api::{run_with_schema_text, Request};
    let mut schema = None;
    let req = match op {
        Operation::Check { sql } => Request::Check { sql },
        Operation::Lineage { sql } => Request::Lineage { sql, schema: None },
        Operation::Prove { left, right } => Request::Prove {
            left,
            right,
            same_tie_breaking: false,
        },
        Operation::Fix {
            sql,
            rules,
            unique_keys,
            schema_text,
        } => {
            schema = schema_text;
            Request::Fix {
                sql,
                rules,
                unique_keys,
                schema: None,
            }
        }
        Operation::Rewrite { sql } => Request::Rewrite {
            sql,
            rules: vec![],
            same_tie_breaking: false,
            congruence: false,
            schema: None,
            facts: None,
            contracts: None,
            admit: Default::default(),
        },
        _ => return error("unsupported"),
    };
    let out = run_with_schema_text(&req, false, schema.as_deref());
    if out.exit_code != 0 {
        return error(if out.exit_code == kumosql_api::EXIT_INPUT {
            "invalid_sql"
        } else {
            "internal"
        });
    }
    let Ok(report) = serde_json::from_str::<Value>(&out.stdout) else {
        return error("internal");
    };
    if op_is_incomplete(&report) {
        return json!({"version":1,"status":"partial","report":report});
    }
    success(report)
}

#[cfg(feature = "native")]
fn op_is_incomplete(report: &Value) -> bool {
    ["unresolved", "gaps"]
        .iter()
        .any(|name| report[name].as_array().is_some_and(|a| !a.is_empty()))
        || report["ties"]["unsupported"]
            .as_array()
            .is_some_and(|gaps| !gaps.is_empty())
        || !report["opaque"].is_null()
        || report["columns"]
            .as_array()
            .is_some_and(|cols| cols.iter().any(|c| !c["unknown"].is_null()))
}
