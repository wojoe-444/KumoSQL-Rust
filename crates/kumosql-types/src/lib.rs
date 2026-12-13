//! GoogleSQL types for KumoSQL-Rust.
//!
//! * [`gtype`]: the type system ([`GType`]), parsing from BigQuery type text, the parser's
//!   `DataType` and dry-run schema fields, and GoogleSQL's implicit coercion and supertype rules.
//! * [`signatures`]: the result types of GoogleSQL operators and built-in functions.
//! * [`infer`]: conservative type inference of queries (pipe syntax included) against a
//!   [`TypeCatalog`]: output columns, per-node types, certain findings and named unknowns.
//! * [`operands`]: operand compatibility checks with actionable fixes.
//! * [`static_checks`]: the eight BigQuery static checks.
//! * [`qualify`]: qualification of bare columns in multi-source selects.
//! * [`schema_snapshot`]: offline `INFORMATION_SCHEMA.COLUMNS` snapshots.
//!
//! The rule everywhere is that unknown is preferred to wrong: nothing here guesses a type, a
//! column or a nullability that the inputs do not fix.
//!
//! SQL text entry points also accept Dataform SQLX. They analyze the SQL outside blocks and
//! resolve literal relation references without executing JavaScript. Computed interpolations
//! remain opaque. Qualification edits only the SQL, preserving the original SQLX source.

pub mod gtype;
pub mod infer;
pub mod operands;
pub mod partition_pruning;
pub mod qualify;
pub mod ratio_check;
pub mod schema_snapshot;
pub mod signatures;
mod sqlx;
pub mod static_checks;

pub use gtype::{
    can_coerce, common_supertype, literal_can_coerce, ExprType, GType, LiteralKind, StructField,
};
pub use infer::{
    infer_ast, infer_query, infer_statement, CatalogColumn, FindingCode, TypeCatalog, TypeFinding,
    TypeInferenceResult, TypedColumn,
};
pub use operands::{
    check_operands, check_operands_sql, OperandFinding, OperandReport, UnknownOperand,
};
pub use qualify::{
    qualify_query, qualify_source, qualify_sql, qualify_statement, AmbiguousColumn,
    QualifiedColumn, QualifyOutcome, QualifyReport,
};
pub use schema_snapshot::{
    check_schema_snapshot, load_schema_snapshot, parse_schema_snapshot, SchemaSnapshot,
    SchemaSnapshotError, SnapshotAge, SnapshotColumn, SnapshotFormat,
};
pub use signatures::{call_type, function_return_type, is_builtin};
pub use static_checks::{
    run_static_checks, run_static_checks_ast, StaticCheckContext, StaticCheckResult, StaticFinding,
    RESERVED_KEYWORDS,
};
