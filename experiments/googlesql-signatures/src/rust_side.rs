//! KumoSQL's current rules on the same calls, through public APIs only.
//!
//! A fixture call runs its own SQL. Analyzer and spec calls are rendered as SQL with the same inputs:
//! a typed value is `CAST(NULL AS T)` (an explicitly typed literal, which GoogleSQL also treats as a
//! non-literal), an untyped literal is a representative literal of its lexical type. The query goes
//! through `kumosql_types::check_operands_sql` with an empty catalog: the first output column's type
//! is the answer, and an inference or operand finding is a rejection.

use kumosql_types::{check_operands_sql, GType, TypeCatalog};
use serde::{Deserialize, Serialize};

use crate::cases::Call;
use crate::resolve::{Input, Ty};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RustOutcome {
    Type { result: String },
    Unknown,
    Rejected { finding: String },
    Failed { error: String },
}

fn type_sql(t: &Ty) -> String {
    t.bigquery()
}

pub fn input_sql(input: &Input) -> String {
    match input {
        Input::Typed(t) => format!("CAST(NULL AS {})", type_sql(t)),
        Input::Null => "NULL".to_string(),
        Input::EmptyArray => "[]".to_string(),
        Input::Literal(t) => match t.kind() {
            "INT64" => "1".to_string(),
            "DOUBLE" => "1.5".to_string(),
            "STRING" => "'1'".to_string(),
            "BYTES" => "b'1'".to_string(),
            "BOOL" => "TRUE".to_string(),
            other => format!("CAST(NULL AS {other})"),
        },
    }
}

/// The SQL for a call.
pub fn call_sql(call: &Call) -> String {
    if call.set == "fixtures" {
        return call.detail.clone();
    }
    let args: Vec<String> = call.inputs.iter().map(input_sql).collect();
    let expr = match (call.function.as_str(), args.as_slice()) {
        ("$add", [a, b]) => format!("{a} + {b}"),
        ("$subtract", [a, b]) => format!("{a} - {b}"),
        ("$multiply", [a, b]) => format!("{a} * {b}"),
        ("$divide", [a, b]) => format!("{a} / {b}"),
        ("$unary_minus", [a]) => format!("-{a}"),
        ("$make_array", _) => format!("[{}]", args.join(", ")),
        (name, _) => format!("{}({})", name.to_ascii_uppercase(), args.join(", ")),
    };
    format!("SELECT {expr} AS x")
}

pub fn run(call: &Call) -> RustOutcome {
    let sql = call_sql(call);
    let catalog = TypeCatalog::default();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        check_operands_sql(&sql, &catalog)
    }));
    let (typed, operands) = match result {
        Err(_) => {
            return RustOutcome::Failed {
                error: "panic".to_string(),
            }
        }
        Ok(Err(e)) => return RustOutcome::Failed { error: e },
        Ok(Ok(pair)) => pair,
    };
    if let Some(f) = typed.findings.first() {
        return RustOutcome::Rejected {
            finding: f.code.as_str().to_string(),
        };
    }
    if !operands.findings.is_empty() {
        return RustOutcome::Rejected {
            finding: "operand".to_string(),
        };
    }
    if let Some(e) = typed.error {
        return RustOutcome::Failed { error: e };
    }
    match typed
        .columns
        .as_ref()
        .and_then(|c| c.get(call.column.unwrap_or(0)))
        .and_then(|c| c.ty.clone())
    {
        Some(GType::Null) => RustOutcome::Type {
            result: "NULL".to_string(),
        },
        Some(t) if t.is_complete() => RustOutcome::Type {
            result: t.to_sql_string(),
        },
        _ => RustOutcome::Unknown,
    }
}
