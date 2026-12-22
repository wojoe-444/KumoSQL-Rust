//! Named, in-memory Malloy documents shared by the CLI and language bindings.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_analysis::malloy_serving::{
    check_serving, ServingInput, ServingOptions, MAX_FILES as MAX_SERVING_FILES,
};
use kumosql_pipeline::malloy_model::{read_malloy_files, MAX_FILES};
use kumosql_pipeline::SchemaFile;

use super::{resolve_model, CliError, Command, Envelope, ErrorKind, FloatArg, Output, ServeOutput};

pub use kumosql_pipeline::malloy_model::MAX_FILE;

/// The main document and any other explicitly provided (relative name, text) pairs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalloyText {
    pub name: String,
    pub text: String,
    pub buffers: Vec<(String, String)>,
}

/// The limits of the two optional checks of `serve`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServeLimits {
    /// `--seeds`: how many synthetic datasets `synthetic` compares (default 8).
    pub seeds: Option<u64>,
    /// `--timeout-seconds`: the time limit of each proof attempt of `equivalence` (default 20).
    pub timeout_seconds: Option<FloatArg>,
}

impl ServeLimits {
    pub(super) fn options(
        &self,
        equivalence: bool,
        synthetic: bool,
    ) -> Result<ServingOptions, CliError> {
        let bad = |message: &str| CliError::new(ErrorKind::BadArguments, message);
        if self.seeds.is_some() && !synthetic {
            return Err(bad("--seeds needs --synthetic"));
        }
        if self.timeout_seconds.is_some() && !equivalence {
            return Err(bad("--timeout-seconds needs --equivalence"));
        }
        let defaults = ServingOptions::default();
        Ok(ServingOptions {
            equivalence,
            synthetic,
            seeds: match self.seeds {
                None => defaults.seeds,
                Some(count @ 1..=1000) => (0..count).collect(),
                Some(_) => return Err(bad("--seeds must be from 1 to 1000")),
            },
            timeout: crate::parity_analysis::parse_timeout(
                self.timeout_seconds,
                "--timeout-seconds",
            )?
            .or(defaults.timeout),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    Read,
    Resolve {
        source: String,
        paths: Vec<String>,
    },
    Serve {
        target: String,
        target_sql: Option<String>,
        /// The key columns of the target, for when its SQL does not show them.
        target_grain: Vec<String>,
        equivalence: bool,
        synthetic: bool,
        limits: ServeLimits,
    },
}

/// Default logical target label when `--target-sql` is provided without `--target`.
pub const DEFAULT_SQL_TARGET: &str = "target_sql";

/// The columns of `--target-grain`, each value one name or several with commas between them.
pub(super) fn grain_columns(values: &[String]) -> Result<Vec<String>, CliError> {
    let columns: Vec<String> = values
        .iter()
        .flat_map(|value| value.split(','))
        .map(|column| column.trim().trim_matches('`').to_string())
        .collect();
    if columns.iter().any(String::is_empty) {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--target-grain expects COLUMN[,COLUMN]",
        ));
    }
    Ok(columns)
}

pub(super) fn resolve_target(target: &str, sql: Option<&str>) -> Result<String, CliError> {
    if sql.is_some_and(|s| s.len() as u64 > MAX_FILE) {
        return Err(CliError::new(
            ErrorKind::BadInput,
            "target SQL exceeds the input size limit",
        ));
    }
    if target.trim().is_empty() {
        if sql.is_some() {
            return Ok(DEFAULT_SQL_TARGET.to_string());
        }
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--target names no table",
        ));
    }
    Ok(target.to_string())
}

// Use portable, canonical names as keys. Only import references may use . and ..
fn valid_name(name: &str) -> bool {
    !name.contains([':', '\\', '\0'])
        && name.split('/').all(|p| !matches!(p, "" | "." | ".."))
        && Path::new(name)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("malloy"))
}

fn imported_name(importer: &str, spec: &str) -> Option<String> {
    if spec.starts_with(['/', '\\']) || spec.contains(':') {
        return None;
    }
    let mut parts: Vec<_> = importer.split('/').collect();
    parts.pop();
    for part in spec.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    Some(parts.join("/"))
}

impl MalloyText {
    fn files(&self, limit: usize) -> Result<BTreeMap<&str, &str>, CliError> {
        if self.buffers.len() >= limit {
            return Err(CliError::new(
                ErrorKind::BadInput,
                format!("at most {limit} Malloy buffers are allowed"),
            ));
        }
        let mut files = BTreeMap::new();
        for (name, text) in std::iter::once((&self.name, &self.text))
            .chain(self.buffers.iter().map(|(name, text)| (name, text)))
        {
            if text.len() as u64 > MAX_FILE {
                return Err(CliError::new(
                    ErrorKind::BadInput,
                    format!("Malloy input exceeds {MAX_FILE} bytes"),
                ));
            }
            if !valid_name(name)
                || files
                    .insert(name.as_str(), text.trim_start_matches('\u{feff}'))
                    .is_some()
            {
                return Err(CliError::new(
                    ErrorKind::BadArguments,
                    "give each buffer a unique relative .malloy name using / separators",
                ));
            }
        }
        Ok(files)
    }

    pub(super) fn run(
        &self,
        operation: &Operation,
        schema: Option<&SchemaFile>,
        pretty: bool,
    ) -> Output {
        let limit = if matches!(operation, Operation::Serve { .. }) {
            MAX_SERVING_FILES
        } else {
            MAX_FILES
        };
        let files = match self.files(limit) {
            Ok(files) => files,
            Err(e) => return Output::error(&e, pretty),
        };
        let model = || {
            let pairs: Vec<_> = files
                .iter()
                .map(|(&name, &text)| (name.to_owned(), text.to_owned()))
                .collect();
            read_malloy_files(&pairs)
        };
        match operation {
            Operation::Read => {
                Output::document(Ok(Envelope::new(Command::Malloy, model())), pretty)
            }
            Operation::Resolve { source, paths } => {
                Output::document(resolve_model(model(), source, paths, schema), pretty)
            }
            Operation::Serve {
                target,
                target_sql,
                target_grain,
                equivalence,
                synthetic,
                limits,
            } => {
                let target = match resolve_target(target, target_sql.as_deref()) {
                    Ok(t) => t,
                    Err(e) => return Output::error(&e, pretty),
                };
                let grain = match grain_columns(target_grain) {
                    Ok(grain) => grain,
                    Err(e) => return Output::error(&e, pretty),
                };
                // Supplying every buffer as a preloaded source would make unimported
                // definitions visible. Only follow imports reachable from the run.
                let loader = |from: &str, spec: &str| {
                    let name = imported_name(from, spec)?;
                    let text = files.get(name.as_str())?;
                    Some((name, (*text).to_owned()))
                };
                let mut input = ServingInput::new(&self.name, files[self.name.as_str()], &target);
                input.load_import = Some(&loader);
                input.schema = schema;
                input.options = match limits.options(*equivalence, *synthetic) {
                    Ok(options) => options,
                    Err(e) => return Output::error(&e, pretty),
                };
                if let Some(sql) = target_sql {
                    input = input.with_target_sql(sql);
                }
                if !grain.is_empty() {
                    input = input.with_target_grain(grain);
                }
                Output::document(
                    Ok(Envelope::new(
                        Command::Serve,
                        ServeOutput {
                            report: check_serving(&input),
                            unread: Vec::new(),
                            resolution: None,
                        },
                    )),
                    pretty,
                )
            }
        }
    }
}
