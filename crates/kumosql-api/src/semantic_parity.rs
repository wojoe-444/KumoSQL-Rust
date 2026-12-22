//! API wrapper for `kumosql semantic-parity`: loads star specs, workbook column masks,
//! schemas, and contracts locally, then delegates analysis to `kumosql_analysis::semantic_parity`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use kumosql_analysis::known_differences::{check_with_known_differences, KnownSet};
use kumosql_analysis::semantic_parity::{
    check_semantic_parity, ParityReport, ParityRequest, ParityStatus, ParityTarget, StarDimension,
};
use kumosql_assets::bi_workbook::refs::split_ref;
use kumosql_assets::bi_workbook::{open_workbook, FieldView, WorkbookView};
use kumosql_contracts::ProverBridge;
use kumosql_facts::SelectionPolicy;
use kumosql_pipeline::SchemaFile;
use kumosql_prover::{Assumption, AssumptionCategory, AssumptionPolicy, ProverSchema};
use serde::Deserialize;

use crate::input::read_text_file;
use crate::parity_models::ModelSelection;
use crate::{
    display_name, proofs::load_contracts, require_file, CliError, Command, Envelope, ErrorKind,
};

/// Upper bound on star specification and JSON workbook files (8 MiB).
pub const MAX_STAR_BYTES: u64 = 8 * 1024 * 1024;

/// The reconciliation-SQL flags of `semantic-parity`, as the text of each flag. The default asks
/// for nothing and leaves `reconciliation_sql` as it was.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileFlags {
    /// `--as-of`: `auto`, `@as_of` or a timestamp.
    pub as_of: Option<String>,
    /// `--key`: the business key columns.
    pub key: Vec<String>,
    /// `--float-tolerance`: `abs:V`, `rel:V` or a bare number (absolute).
    pub float_tolerance: Option<String>,
    /// `--known-differences`: a YAML or JSON file of accepted differences
    /// ([`kumosql_analysis::known_differences`]). A pair that differs only inside its entries is
    /// reported as `known_difference`.
    pub known_differences: Option<std::path::PathBuf>,
    /// `--old-model` and `--new-model`: the names the entries' `models` are matched against.
    pub old_model: Option<String>,
    pub new_model: Option<String>,
}

/// Read a known-differences file, with the model names to match its entries against.
pub(crate) fn load_known(
    path: &Path,
    old_model: Option<&str>,
    new_model: Option<&str>,
) -> Result<KnownSet, CliError> {
    require_file(path, "known-differences file")?;
    let entries = kumosql_analysis::known_differences::load(path)
        .map_err(|e| CliError::new(ErrorKind::BadInput, e.0))?;
    Ok(KnownSet {
        entries,
        old_model: old_model.map(str::to_string),
        new_model: new_model.map(str::to_string),
    })
}

/// [`load_known`] when a file is given; without one there are no entries for model names to match.
pub(crate) fn load_known_opt(
    path: Option<&Path>,
    old_model: Option<&str>,
    new_model: Option<&str>,
) -> Result<Option<KnownSet>, CliError> {
    if path.is_none() && (old_model.is_some() || new_model.is_some()) {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--old-model and --new-model need --known-differences",
        ));
    }
    path.map(|path| load_known(path, old_model, new_model))
        .transpose()
}

impl ReconcileFlags {
    /// The known differences to read the verdict through, when `--known-differences` was given.
    pub fn known_set(&self) -> Result<Option<KnownSet>, CliError> {
        load_known_opt(
            self.known_differences.as_deref(),
            self.old_model.as_deref(),
            self.new_model.as_deref(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.as_of.is_none() && self.key.is_empty() && self.float_tolerance.is_none()
    }

    /// The generator options, with column types taken from `schema` where they agree.
    pub fn options(
        &self,
        schema: Option<&ProverSchema>,
    ) -> Result<Option<kumosql_prover::ReconcileOptions>, CliError> {
        if self.is_empty() {
            return Ok(None);
        }
        let bad = |e: kumosql_prover::ReconcileSqlError| {
            CliError::new(ErrorKind::BadArguments, e.to_string())
        };
        if self.float_tolerance.is_some() && self.key.is_empty() {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--float-tolerance needs --key",
            ));
        }
        let mut options = kumosql_prover::ReconcileOptions {
            key: self
                .key
                .iter()
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
                .collect(),
            ..Default::default()
        };
        if let Some(text) = &self.as_of {
            options.snapshot = Some(kumosql_prover::SnapshotPin::parse(text).map_err(bad)?);
        }
        if let Some(text) = &self.float_tolerance {
            options.tolerance = Some(kumosql_prover::NumericTolerance::parse(text).map_err(bad)?);
        }
        if let Some(schema) = schema {
            options.column_types = kumosql_prover::reconcile::column_types_from_schema(schema);
        }
        Ok(Some(options))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StarSpec {
    fact_name: String,
    fact_sql: String,
    #[serde(default)]
    dimensions: Vec<StarDimension>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum JsonWorkbookColumns {
    List(Vec<String>),
    Object { columns: Vec<String> },
}

fn load_star(path: &Path) -> Result<ParityTarget, CliError> {
    let text = read_text_file(
        path,
        "star specification file",
        MAX_STAR_BYTES,
        ErrorKind::NotReadable,
    )?;
    let spec: StarSpec = serde_json::from_str(&text).map_err(|_| {
        CliError::new(
            ErrorKind::BadInput,
            format!(
                "the star specification {} is not valid JSON with fact_name, fact_sql and dimensions",
                display_name(path)
            ),
        )
    })?;
    if spec.fact_name.trim().is_empty() || spec.fact_sql.trim().is_empty() {
        return Err(CliError::new(
            ErrorKind::BadInput,
            "the star specification requires nonempty fact_name and fact_sql",
        ));
    }
    Ok(ParityTarget::Star {
        fact_name: spec.fact_name,
        fact_sql: spec.fact_sql,
        dimensions: spec.dimensions,
    })
}

/// Strip Tableau field brackets and derivation qualifiers (for example `[none:sales_region:nk]` -> `sales_region`).
fn normalize_workbook_field(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let part = if let Some(parts) = split_ref(trimmed) {
        parts.into_iter().last()?
    } else {
        trimmed.trim_matches(['[', ']']).to_string()
    };
    if part.starts_with("Calculation_")
        || part.starts_with("Multiple Values")
        || part == ":Measure Names"
    {
        return None;
    }
    // Tableau shelf/filter names often wrap the base field as `prefix:field_name:suffix`.
    let segments: Vec<&str> = part.split(':').collect();
    let base = if segments.len() == 3 && !segments[1].is_empty() {
        segments[1]
    } else {
        part.as_str()
    };
    let clean = base.trim().to_lowercase();
    (!clean.is_empty()).then_some(clean)
}

fn collect_tableau_columns(view: &WorkbookView) -> Vec<String> {
    // Index datasource fields by `(datasource_key, internal_name)` and `(datasource_key, caption)`.
    let mut by_ds_name: BTreeMap<(String, String), &FieldView> = BTreeMap::new();
    let mut ds_fields: Vec<&FieldView> = Vec::new();
    for ds in &view.datasources {
        for field in &ds.fields {
            ds_fields.push(field);
            by_ds_name.insert((ds.caption.clone(), field.name.clone()), field);
            by_ds_name.insert((ds.name.clone(), field.name.clone()), field);
        }
    }

    let mut cols = BTreeSet::new();
    let push_field_ref = |cols: &mut BTreeSet<String>, ds: &str, name: &str, caption: &str| {
        if let Some(field) = by_ds_name.get(&(ds.to_string(), name.to_string())) {
            if field.formula.is_some() {
                // Calculated fields are expanded via `through_calculations`.
                return;
            }
            if let Some(remote) = &field.remote {
                if let Some(norm) = normalize_workbook_field(remote) {
                    cols.insert(norm);
                    return;
                }
            }
        }
        if let Some(norm) = normalize_workbook_field(name) {
            cols.insert(norm);
        } else if let Some(norm) = normalize_workbook_field(caption) {
            cols.insert(norm);
        }
    };

    for sheet in &view.worksheets {
        for f in &sheet.fields {
            push_field_ref(&mut cols, &f.datasource, &f.name, &f.caption);
        }
        for f in &sheet.through_calculations {
            push_field_ref(&mut cols, &f.datasource, &f.name, &f.caption);
        }
        for filt in &sheet.filters {
            push_field_ref(&mut cols, &filt.datasource, &filt.field, &filt.caption);
        }
    }
    for ds in &view.datasources {
        for filt in &ds.filters {
            push_field_ref(&mut cols, &filt.datasource, &filt.field, &filt.caption);
        }
    }

    // If no worksheets are present, fall back to non-calculated datasource columns.
    if cols.is_empty() && view.worksheets.is_empty() {
        for field in ds_fields {
            if field.formula.is_some() {
                continue;
            }
            let raw = field.remote.as_deref().unwrap_or(&field.name);
            if let Some(norm) = normalize_workbook_field(raw) {
                cols.insert(norm);
            }
        }
    }

    cols.into_iter().collect()
}

/// Extract referenced column names from a local BI workbook (`.twb`, `.twbx`) or a JSON
/// column list (`["col_a", "col_b"]` or `{"columns": [...]}`).
pub fn extract_workbook_columns(path: &Path) -> Result<Vec<String>, String> {
    if !path.is_file() {
        return Err(format!(
            "the workbook file {} does not exist",
            display_name(path)
        ));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "twb" | "twbx" => {
            let book = open_workbook(path).map_err(|_| {
                format!(
                    "the workbook {} could not be read as a Tableau workbook",
                    display_name(path)
                )
            })?;
            Ok(collect_tableau_columns(&book.view()))
        }
        "json" => {
            let text = read_text_file(
                path,
                "workbook file",
                MAX_STAR_BYTES,
                ErrorKind::NotReadable,
            )
            .map_err(|e| e.message)?;
            let parsed: JsonWorkbookColumns = serde_json::from_str(&text).map_err(|_| {
                format!(
                    "the workbook {} is not valid JSON column list",
                    display_name(path)
                )
            })?;
            let list = match parsed {
                JsonWorkbookColumns::List(v) => v,
                JsonWorkbookColumns::Object { columns } => columns,
            };
            let cols: BTreeSet<String> = list
                .into_iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            Ok(cols.into_iter().collect())
        }
        _ => Err(format!(
            "unsupported workbook extension for {} (expected .twb, .twbx, or .json)",
            display_name(path)
        )),
    }
}

/// What a proof may use, what its contracts assume, and the contracts left out with the reason.
type ProverInputs = (Option<ProverSchema>, Vec<String>, Vec<String>);

fn build_prover_schema(
    schema: Option<&SchemaFile>,
    contracts: Option<&Path>,
    now: Option<i64>,
) -> Result<ProverInputs, CliError> {
    let mut tables = crate::sql::prover_schema_from_schema(schema);
    let mut contract_notes = Vec::new();
    let mut excluded = Vec::new();
    if let Some(contracts_path) = contracts {
        let set = load_contracts(contracts_path)?;
        let bridge = ProverBridge::from_contracts(
            &set,
            SelectionPolicy::contractual(),
            &crate::parity_core::admission_ctx(now),
        );
        let applied = bridge.apply(&mut tables);
        let notes = bridge.notes(&applied);
        contract_notes = notes.assumptions;
        excluded = crate::parity_core::excluded_contract_lines(&set, &bridge);
    } else if now.is_some() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--now needs --contracts",
        ));
    }
    Ok((
        (!tables.is_empty()).then_some(tables),
        contract_notes,
        excluded,
    ))
}

/// Check semantic information parity between a legacy SQL query and either a replacement query or
/// a star specification file.
#[allow(clippy::too_many_arguments)]
pub fn semantic_parity(
    legacy_sql: &str,
    replacement_sql: Option<&str>,
    columns: Option<&[String]>,
    star: Option<&Path>,
    workbook: Option<&Path>,
    contracts: Option<&Path>,
    schema: Option<&Path>,
    same_tie_breaking: bool,
    congruence: bool,
    shared_choice: bool,
) -> Result<Envelope<ParityReport>, CliError> {
    semantic_parity_with_policy(
        legacy_sql,
        replacement_sql,
        columns,
        star,
        workbook,
        contracts,
        schema,
        same_tie_breaking,
        congruence,
        shared_choice,
        &AssumptionPolicy::default(),
    )
}

/// As [`semantic_parity`], deciding admission under `admission`: the report's
/// `admission_permitted` follows the policy and `admission_rules` names the rules.
#[allow(clippy::too_many_arguments)]
pub fn semantic_parity_with_policy(
    legacy_sql: &str,
    replacement_sql: Option<&str>,
    columns: Option<&[String]>,
    star: Option<&Path>,
    workbook: Option<&Path>,
    contracts: Option<&Path>,
    schema: Option<&Path>,
    same_tie_breaking: bool,
    congruence: bool,
    shared_choice: bool,
    admission: &AssumptionPolicy,
) -> Result<Envelope<ParityReport>, CliError> {
    let loaded = crate::load_schema(schema)?;
    semantic_parity_with_schema(
        legacy_sql,
        replacement_sql,
        columns,
        star,
        workbook,
        contracts,
        loaded.as_ref(),
        same_tie_breaking,
        congruence,
        shared_choice,
        admission,
        &ReconcileFlags::default(),
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn semantic_parity_with_schema(
    legacy_sql: &str,
    replacement_sql: Option<&str>,
    columns: Option<&[String]>,
    star: Option<&Path>,
    workbook: Option<&Path>,
    contracts: Option<&Path>,
    schema: Option<&SchemaFile>,
    same_tie_breaking: bool,
    congruence: bool,
    shared_choice: bool,
    admission: &AssumptionPolicy,
    reconcile: &ReconcileFlags,
    models: Option<&ModelSelection>,
    now: Option<i64>,
) -> Result<Envelope<ParityReport>, CliError> {
    let mut named = reconcile.clone();
    let mut sides = None;
    let (mut legacy_sql, mut replacement_sql) = (legacy_sql, replacement_sql);
    if let Some(selection) = models {
        if !legacy_sql.trim().is_empty() || replacement_sql.is_some() || star.is_some() {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--model takes the two sides from the project: give no SQL and no --star",
            ));
        }
        let (left, right) = crate::parity_models::resolve(selection, schema)?;
        if named.known_differences.is_some() {
            named.old_model.get_or_insert_with(|| left.model.clone());
            named.new_model.get_or_insert_with(|| right.model.clone());
        }
        sides = Some((left, right));
    }
    let reconcile = &named;
    if let Some((left, right)) = &sides {
        legacy_sql = &left.sql;
        replacement_sql = Some(&right.sql);
    }
    let target = match (replacement_sql, star) {
        (Some(sql), None) => ParityTarget::Single {
            name: "replacement".into(),
            sql: sql.to_string(),
        },
        (None, Some(path)) => load_star(path)?,
        (Some(_), Some(_)) => {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "give either replacement SQL or --star, not both",
            ));
        }
        (None, None) => {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "give either replacement SQL or --star",
            ));
        }
    };

    let column_mask = match (columns, workbook) {
        (Some(_), Some(_)) => {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "give either --columns or --workbook, not both",
            ));
        }
        (Some(cols), None) => {
            let cleaned: Vec<String> = cols
                .iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if cleaned.is_empty() {
                return Err(CliError::new(
                    ErrorKind::BadArguments,
                    "column mask must name at least one column",
                ));
            }
            Some(cleaned)
        }
        (None, Some(path)) => {
            let extracted = extract_workbook_columns(path)
                .map_err(|msg| CliError::new(ErrorKind::BadInput, msg))?;
            if extracted.is_empty() {
                return Err(CliError::new(
                    ErrorKind::BadInput,
                    format!("no referenced columns were found in {}", display_name(path)),
                ));
            }
            Some(extracted)
        }
        (None, None) => None,
    };

    let (prover_schema, contract_assumptions, excluded_contracts) =
        build_prover_schema(schema, contracts, now)?;
    let known = reconcile.known_set()?;
    let reconcile = reconcile.options(prover_schema.as_ref())?;
    let request = ParityRequest {
        legacy_sql: legacy_sql.to_string(),
        target,
        column_mask,
        schema: prover_schema,
        same_tie_breaking,
        congruence,
        shared_choice,
        admission: *admission,
        reconcile,
    };
    let mut report = match &known {
        Some(known) => check_with_known_differences(&request, known),
        None => check_semantic_parity(&request),
    };
    for note in contract_assumptions {
        if !report.assumptions.contains(&note) {
            report.assumptions.push(note.clone());
            report.assumption_details.push(Assumption::declared(
                AssumptionCategory::Data,
                "contract_declaration",
                None,
                note,
            ));
        }
        if report.status == ParityStatus::Equivalent {
            report.status = ParityStatus::ParityWithAssumptions;
        }
    }
    report.excluded_contracts = excluded_contracts;
    if let Some((left, right)) = sides {
        report.left = Some(left);
        report.right = Some(right);
    }
    Ok(Envelope::new(Command::SemanticParity, report))
}
