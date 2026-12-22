//! Where the tables of the two sides of `fingerprint-sql --project` are.

use clap::Args;
use kumosql_cli::TableLocation;

/// Each part changes the target that a model of the project has, so a project with several datasets
/// keeps them.
#[derive(Args, Debug, Default)]
pub struct TablePlaceArgs {
    /// The Google Cloud project that holds the tables before the change (with --project).
    #[arg(long, value_name = "NAME", requires = "project")]
    before_gcp_project: Option<String>,
    /// The Google Cloud project that holds the tables after the change (with --project).
    #[arg(long, value_name = "NAME", requires = "project")]
    after_gcp_project: Option<String>,
    /// Text added to each dataset before the change, as Dataform's schema suffix (with --project).
    #[arg(
        long,
        value_name = "TEXT",
        requires = "project",
        allow_hyphen_values = true
    )]
    before_dataset_suffix: Option<String>,
    /// Text added to each dataset after the change, as Dataform's schema suffix: `_dev` reads
    /// `mart_dev` for a model in `mart` (with --project).
    #[arg(
        long,
        value_name = "TEXT",
        requires = "project",
        allow_hyphen_values = true
    )]
    after_dataset_suffix: Option<String>,
    /// Text put before each table name before the change (with --project).
    #[arg(long, value_name = "TEXT", requires = "project")]
    before_table_prefix: Option<String>,
    /// Text put before each table name after the change (with --project).
    #[arg(long, value_name = "TEXT", requires = "project")]
    after_table_prefix: Option<String>,
    /// Text added to each table name before the change (with --project).
    #[arg(
        long,
        value_name = "TEXT",
        requires = "project",
        allow_hyphen_values = true
    )]
    before_table_suffix: Option<String>,
    /// Text added to each table name after the change (with --project).
    #[arg(
        long,
        value_name = "TEXT",
        requires = "project",
        allow_hyphen_values = true
    )]
    after_table_suffix: Option<String>,
}

impl TablePlaceArgs {
    /// The places of the two sides, before and after. Their datasets are separate options.
    pub fn locations(self) -> (TableLocation, TableLocation) {
        let place = |project, dataset_suffix: Option<String>, prefix: Option<String>, suffix| {
            TableLocation {
                project,
                dataset: None,
                dataset_suffix: dataset_suffix.unwrap_or_default(),
                table_prefix: prefix.unwrap_or_default(),
                table_suffix: Option::unwrap_or_default(suffix),
            }
        };
        (
            place(
                self.before_gcp_project,
                self.before_dataset_suffix,
                self.before_table_prefix,
                self.before_table_suffix,
            ),
            place(
                self.after_gcp_project,
                self.after_dataset_suffix,
                self.after_table_prefix,
                self.after_table_suffix,
            ),
        )
    }
}
