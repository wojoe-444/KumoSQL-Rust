//! The one door to BigQuery, opened only on request.
//!
//! No tool reaches the network unless its call asks for it: `check_query dry_run=true project=...`,
//! `profile_table project=...` and `join_profile project=...` (a free dry run; the last two run a
//! query only with `run=true`, under the byte cap). Everything goes through a [`Warehouse`], which
//! holds a `kumosql-bq` transport and token provider. The binary builds the real HTTPS transport
//! (feature `bigquery`); tests hand in `kumosql_bq::MockTransport`, so no test ever opens a socket.

use std::collections::BTreeMap;
use std::sync::Arc;

use kumosql_bq::{BqTransport, DryRunResult, Field, TokenProvider};

/// How the server talks to BigQuery when a call asks it to.
pub struct Warehouse {
    pub transport: Arc<dyn BqTransport>,
    pub token: Arc<dyn TokenProvider>,
    /// The byte cap of Settings → Scopes: the most one plan may process.
    pub byte_cap: u64,
    /// BigQuery's job location, when one is set.
    pub location: Option<String>,
}

impl std::fmt::Debug for Warehouse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Warehouse")
            .field("byte_cap", &self.byte_cap)
            .field("location", &self.location)
            .finish()
    }
}

impl Warehouse {
    pub fn new(
        transport: Arc<dyn BqTransport>,
        token: Arc<dyn TokenProvider>,
        byte_cap: u64,
    ) -> Self {
        Warehouse {
            transport,
            token,
            byte_cap,
            location: None,
        }
    }

    /// BigQuery's free planning step: no data is read and nothing is billed.
    pub fn dry_run(&self, sql: &str, project: &str) -> Result<DryRunResult, String> {
        kumosql_bq::dry_run(
            sql,
            project,
            self.location.as_deref(),
            self.transport.as_ref(),
            self.token.as_ref(),
        )
        .map_err(|e| e.to_string())
    }

    /// The columns of `table` (with nested fields), from a free `SELECT *` dry run.
    pub fn table_fields(&self, table: &str, project: &str) -> Result<Vec<Field>, String> {
        let quoted = kumosql_sql::quote_table_path(table).map_err(|e| e.to_string())?;
        let result = self.dry_run(&format!("SELECT * FROM {quoted}"), project)?;
        if !result.ok {
            return Err(result
                .error_message
                .unwrap_or_else(|| "BigQuery rejected the dry run".into()));
        }
        Ok(result.schema)
    }

    /// The profile executor of `kumosql-analysis` for `table` in `project`, under the byte cap.
    pub fn executor<'a>(
        &'a self,
        project: &str,
        schemas: BTreeMap<String, Vec<Field>>,
    ) -> kumosql_analysis::data_profile::BigQueryExecutor<'a> {
        let mut executor = kumosql_analysis::data_profile::BigQueryExecutor::new(
            project,
            self.transport.as_ref(),
            self.token.as_ref(),
            self.byte_cap,
            schemas,
        );
        executor.location = self.location.clone();
        executor
    }
}

/// Bytes in words: `1.2 GB`.
pub fn human(bytes: u64) -> String {
    kumosql_bq::human_bytes(bytes)
}

/// `1,234,567`.
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn thousands_groups_digits() {
        assert_eq!(super::thousands(0), "0");
        assert_eq!(super::thousands(1234567), "1,234,567");
        assert_eq!(super::thousands(100), "100");
    }
}
