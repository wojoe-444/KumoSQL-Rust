//! KumoSQL's view of a case, through its public library APIs only: the parser
//! (`kumosql_sql::parser::parse_statement_strict`), type inference (`kumosql_types::infer_ast`),
//! operand checks (`kumosql_types::check_operands`), lineage (`kumosql_pipeline::lineage::trace_query`) and the BigQuery static checks.

use std::collections::BTreeSet;

use kumosql_pipeline::lineage::{trace_query, Catalog as LineageCatalog};
use kumosql_sql::ast::TableName;
use kumosql_sql::SqlError;
use kumosql_types::{
    check_operands, infer_ast, run_static_checks, GType, StaticCheckContext, TypeCatalog,
};

use crate::corpus::{Case, Catalog};
use crate::facts::{Facts, RejectStage, Verdict};
use crate::types::normalize_type;

struct Lineage<'a> {
    tables: &'a [(String, Vec<(String, String)>)],
}

impl LineageCatalog for Lineage<'_> {
    fn resolve(&self, table: &TableName) -> Option<String> {
        let name = table.name.to_lowercase();
        self.tables
            .iter()
            .find(|(t, _)| *t == name)
            .map(|(t, _)| t.clone())
    }

    fn columns(&self, key: &str) -> Option<Vec<String>> {
        self.tables
            .iter()
            .find(|(t, _)| t == key)
            .map(|(_, cols)| cols.iter().map(|(c, _)| c.clone()).collect())
    }
}

/// The catalog KumoSQL sees for a case (with the case's planted override, if any).
pub fn tables_for(case: &Case, catalog: &Catalog) -> Vec<(String, Vec<(String, String)>)> {
    catalog
        .tables
        .iter()
        .map(|t| {
            let over = case.rust_catalog_override.get(&t.name);
            let cols = t
                .columns
                .iter()
                .map(|(c, ty)| {
                    let ty = over.and_then(|o| o.get(c)).unwrap_or(ty);
                    (c.clone(), ty.clone())
                })
                .collect();
            (t.name.to_lowercase(), cols)
        })
        .collect()
}

pub fn rust_facts(case: &Case, catalog: &Catalog) -> Facts {
    let tables = tables_for(case, catalog);
    let statement = match kumosql_sql::parser::parse_statement_strict(&case.sql) {
        Ok(s) => s,
        Err(e) => {
            let location = match &e {
                SqlError::Parse { line, column, .. } | SqlError::Lex { line, column, .. } => {
                    Some((*line as u32, *column as u32))
                }
                _ => None,
            };
            return Facts {
                verdict: Verdict::Rejected {
                    stage: RejectStage::Syntax,
                    message: e.message(),
                    location,
                },
                ..Facts::default()
            };
        }
    };
    let Some(query) = statement.query() else {
        return Facts {
            verdict: Verdict::Rejected {
                stage: RejectStage::Analysis,
                message: "not a query".into(),
                location: None,
            },
            ..Facts::default()
        };
    };

    let mut type_catalog = TypeCatalog::new().complete();
    for (name, cols) in &tables {
        let pairs: Vec<(&str, &str)> = cols.iter().map(|(c, t)| (c.as_str(), t.as_str())).collect();
        type_catalog.add_type_strings(name, &pairs);
    }
    let inferred = infer_ast(query, &type_catalog);
    let operands = check_operands(query, &inferred);

    let mut ctx = StaticCheckContext::new();
    for (name, cols) in &tables {
        let names: Vec<&str> = cols.iter().map(|(c, _)| c.as_str()).collect();
        ctx = ctx.with_table(name, &names);
    }
    let statics = run_static_checks(&case.sql, &ctx);
    let mut notes: Vec<String> = statics
        .findings
        .iter()
        .map(|f| format!("static check {}: {}", f.check, f.what))
        .collect();
    notes.extend(
        inferred
            .unknowns
            .iter()
            .map(|(what, why)| format!("unknown {what}: {why}")),
    );

    let mut findings: Vec<String> = inferred
        .findings
        .iter()
        .map(|f| format!("{}: {}", f.code.as_str(), f.message))
        .collect();
    findings.extend(
        operands
            .findings
            .iter()
            .map(|f| format!("{}: {}", f.code.as_str(), f.what)),
    );
    findings.dedup();
    if !findings.is_empty() {
        let message = findings.join("; ");
        return Facts {
            verdict: Verdict::Rejected {
                stage: RejectStage::Analysis,
                message,
                location: None,
            },
            notes,
            ..Facts::default()
        };
    }
    if let Some(error) = &inferred.error {
        notes.push(format!("inference error: {error}"));
    }

    let columns = inferred.columns.as_ref().map(|cols| {
        cols.iter()
            .map(|c| {
                let ty =
                    c.ty.as_ref()
                        .filter(|t| t.is_complete() && !matches!(t, GType::Unknown))
                        .map(|t| normalize_type(&t.to_string()));
                (c.name.clone(), ty)
            })
            .collect()
    });

    let lineage = Lineage { tables: &tables };
    let (tables_read, columns_read, provenance) = match trace_query(query, &lineage, None) {
        Ok(trace) => {
            let tables_read: BTreeSet<String> =
                trace.tables.iter().map(|t| t.key.to_lowercase()).collect();
            let columns_read: BTreeSet<String> = trace
                .consumed
                .iter()
                .map(|r| format!("{}.{}", r.table.to_lowercase(), r.column.to_lowercase()))
                .collect();
            let provenance = if trace.opaque.is_some() {
                notes.push(format!(
                    "lineage opaque: {}",
                    trace.opaque.as_deref().unwrap_or("")
                ));
                None
            } else {
                Some(
                    trace
                        .columns
                        .iter()
                        .map(|c| {
                            if let Some(u) = &c.unknown {
                                notes.push(format!("lineage unknown for {}: {u}", c.name));
                            }
                            c.sources
                                .iter()
                                .map(|r| {
                                    format!(
                                        "{}.{}",
                                        r.table.to_lowercase(),
                                        r.column.to_lowercase()
                                    )
                                })
                                .collect()
                        })
                        .collect(),
                )
            };
            if !trace.unresolved.is_empty() {
                notes.push(format!(
                    "lineage unresolved: {}",
                    trace
                        .unresolved
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            (Some(tables_read), Some(columns_read), provenance)
        }
        Err(_) => (None, None, None),
    };

    Facts {
        verdict: Verdict::Accepted,
        columns,
        tables: tables_read,
        columns_read,
        provenance,
        notes,
        ..Facts::default()
    }
}
