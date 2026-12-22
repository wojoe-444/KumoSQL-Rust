//! `profile-sql`: the queries that profile a warehouse table, written for the caller to run.
//!
//! [`crate::data_profile`] runs the same queries on local rows.

use std::path::PathBuf;

use kumosql_analysis::data_profile::{
    profile_plan, Item, ProfileOptions, ProfileQuery, DEFAULT_CHUNK,
};
use kumosql_analysis::reconcile::SchemaExecutor;
use serde::Serialize;

use crate::local_data::{failure, split_names};
use crate::parity_analysis::{bad_args, bad_input, ensure_readonly_output};
use crate::{display_name, load_schema, CliError, Command, Envelope, FloatArg};

/// What [`profile_sql`] writes queries for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProfileSqlArgs {
    /// Tables of the schema file.
    pub tables: Vec<String>,
    /// The columns and types of the tables. Same formats as `prove --schema`.
    pub schema: Option<PathBuf>,
    /// Only these columns (empty: all).
    pub columns: Vec<String>,
    pub exclude: Vec<String>,
    /// Read a random share of the table with `TABLESAMPLE`.
    pub sample_percent: Option<FloatArg>,
    /// One SQL condition applied to the rows first.
    pub row_filter: Option<String>,
    /// How many of the most common values are listed per column.
    pub top_values: usize,
    /// Leave out the minimum and maximum of text columns and the most common values.
    pub hide_values: bool,
    /// Count distinct values with `APPROX_COUNT_DISTINCT`.
    pub approximate: bool,
    pub max_columns: usize,
}

/// A column, `STRUCT` field or array element that the results describe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProfiledColumn {
    /// The number in the names of its figures: `c0_n`, `c0_d` and `kumo_col` for index 0.
    pub index: usize,
    /// `address.city` for a field and `tags[]` for the elements of an array.
    pub name: String,
    /// `None` when the schema does not give it: only the values that are not NULL are counted.
    #[serde(rename = "type")]
    pub ty: Option<String>,
    /// `numeric`, `string`, `boolean`, `temporal`, `array` or `other`.
    pub kind: String,
    /// What is counted: `rows`, or `elements` inside an array.
    pub unit: &'static str,
}

/// A column without figures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedColumn {
    pub name: String,
    pub reason: String,
}

/// The queries for one table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableProfileSql {
    pub table: String,
    pub columns: Vec<ProfiledColumn>,
    pub queries: Vec<ProfileQuery>,
    pub skipped: Vec<SkippedColumn>,
}

/// The output of [`profile_sql`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProfileSqlOutput {
    /// Always false: the queries are for you to run.
    pub executed: bool,
    pub tables: Vec<TableProfileSql>,
}

fn profiled(item: Item) -> ProfiledColumn {
    ProfiledColumn {
        index: item.index,
        name: item.name,
        ty: Some(item.r#type).filter(|ty| !ty.is_empty() && ty != "ARRAY<>"),
        kind: item.kind,
        unit: if item.unnests.is_empty() {
            "rows"
        } else {
            "elements"
        },
    }
}

/// `kumosql profile-sql`: read-only queries that count rows, nulls and distinct values and find
/// the range, quartiles and most common values of every column. Nothing is run.
pub fn profile_sql(args: &ProfileSqlArgs) -> Result<Envelope<ProfileSqlOutput>, CliError> {
    if args.tables.is_empty() {
        return Err(bad_args("give at least one table"));
    }
    let path = args
        .schema
        .as_deref()
        .ok_or_else(|| bad_args("--schema is required: it lists the columns to profile"))?;
    let schema = load_schema(Some(path))?.unwrap_or_default();
    let columns = split_names(&args.columns);
    let options = ProfileOptions {
        include: (!columns.is_empty()).then_some(columns),
        exclude: split_names(&args.exclude),
        sample_percent: args.sample_percent.map(FloatArg::get),
        row_filter: args.row_filter.clone(),
        top_values: args.top_values,
        include_values: !args.hide_values,
        approximate: args.approximate,
        max_columns: args.max_columns,
        chunk_size: DEFAULT_CHUNK,
        generated_at: None,
    };
    let executor = SchemaExecutor::new(&schema);
    let mut tables = Vec::with_capacity(args.tables.len());
    for table in &args.tables {
        if schema.resolve(table).is_none() {
            return Err(bad_input(format!(
                "a TABLE is not in the schema file {}, or several of its tables have that name",
                display_name(path)
            )));
        }
        let plan = profile_plan(table, &executor, &options).map_err(failure)?;
        for query in &plan.queries {
            ensure_readonly_output(&query.sql, "profile query")?;
        }
        let skipped = plan.skipped.into_iter().map(|mut column| SkippedColumn {
            name: column.remove("name").unwrap_or_default(),
            reason: column.remove("reason").unwrap_or_default(),
        });
        tables.push(TableProfileSql {
            table: table.clone(),
            columns: plan.items.into_iter().map(profiled).collect(),
            queries: plan.queries,
            skipped: skipped.collect(),
        });
    }
    Ok(Envelope::new(
        Command::ProfileSql,
        ProfileSqlOutput {
            executed: false,
            tables,
        },
    ))
}
