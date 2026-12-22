//! Flags that sibling commands share, declared once and flattened into each. Every conversion to
//! the API destructures its struct, so a new field does not compile until it is passed on.
//!
//! A command takes one of these only when its engine reads the option.

use std::path::PathBuf;

use clap::Args;
use kumosql_cli::{CliError, RefactorAdmission};

/// Declares a `--compiled` (also `--compiled-graph`) flag with the help of one kind of command:
/// what a compiled graph is used for differs between them.
macro_rules! compiled_args {
    ($(#[$($help:tt)*])+ $name:ident $(, $extra:ident = $value:literal)?) => {
        #[derive(Args, Debug, Clone, Default)]
        pub(crate) struct $name {
            $(#[$($help)*])+
            #[arg(long, visible_alias = "compiled-graph", value_name = "FILE" $(, $extra = $value)?)]
            pub(crate) compiled: Option<PathBuf>,
        }
    };
}

compiled_args!(
    /// Local JSON output of `dataform compile --json` (also --compiled-graph). Its SQL, targets,
    /// dependencies and declarations are the source of truth; PROJECT_DIR still supplies the
    /// `.sqlx` paths and any action the graph does not list. The output reports how many actions
    /// came from each (`resolution`).
    CompiledArg
);
compiled_args!(
    /// Compiled Dataform graph (dataform compile --json) of the project.
    ProjectGraphArg
);
compiled_args!(
    /// With --project: local JSON output of `dataform compile --json` (also --compiled-graph).
    /// Its SQL, targets, dependencies and declarations are the source of truth; --project still
    /// supplies the `.sqlx` paths and any action the graph does not list.
    OptionalProjectGraphArg,
    requires = "project"
);
compiled_args!(
    /// Local JSON output of `dataform compile --json` (also --compiled-graph) of --project: its
    /// SQL, targets, dependencies and declarations are the source of truth. Not used without
    /// --project.
    CubeProjectGraphArg
);
compiled_args!(
    /// Compiled Dataform graph (dataform compile --json, also --compiled-graph): its
    /// dependencies and declarations complete what the raw files name. The patch still edits
    /// the original `.sqlx` text.
    PatchGraphArg
);
compiled_args!(
    /// Local JSON output of `dataform compile --json` (also --compiled-graph): the columns it
    /// resolves for the tables the given tables read, when --schema does not list them
    /// (names only: never a key or NOT NULL column). The output counts the origin of each
    /// table's columns in `column_sources`.
    ColumnGraphArg
);

/// What `check` and `project-checks` read beside the project.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct ProjectKnowledgeArgs {
    /// Assume that these columns identify a row of TABLE; repeatable.
    #[arg(long, value_name = "TABLE=COL[,COL]")]
    assume_grain: Vec<String>,
    /// Time zones, units and scales of columns kept outside the project: a JSON or YAML object
    /// such as {"orders.created_at": {"timezone": "UTC"}}.
    #[arg(long, value_name = "FILE")]
    column_attributes: Option<PathBuf>,
    /// A folder of Markdown docs that describe tables, their keys and columns; repeatable.
    #[arg(long, value_name = "DIR")]
    docs: Vec<PathBuf>,
    /// A folder of .malloy files, whose primary keys and fields are read; repeatable.
    #[arg(long, value_name = "DIR")]
    malloy: Vec<PathBuf>,
    /// A folder of saved data profiles (`data-profile --save`): they say which keys repeat.
    #[arg(long, value_name = "DIR")]
    profiles: Option<PathBuf>,
}

impl ProjectKnowledgeArgs {
    /// Whether an option was given.
    pub(crate) fn any(&self) -> bool {
        let Self {
            assume_grain,
            column_attributes,
            docs,
            malloy,
            profiles,
        } = self;
        !assume_grain.is_empty()
            || column_attributes.is_some()
            || !docs.is_empty()
            || !malloy.is_empty()
            || profiles.is_some()
    }

    pub(crate) fn inputs(self) -> kumosql_api::McpCallInputs {
        let Self {
            assume_grain,
            column_attributes,
            docs,
            malloy,
            profiles,
        } = self;
        kumosql_api::McpCallInputs {
            assume_grain,
            column_attributes,
            docs,
            malloy,
            profiles_dir: profiles,
            ..Default::default()
        }
    }
}

/// What `check-malloy` reads about the keys and columns of the tables.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct TableKnowledgeArgs {
    /// With --project: assume that these columns identify a row of TABLE; repeatable.
    #[arg(long, value_name = "TABLE=COL[,COL]", requires = "project")]
    assume_grain: Vec<String>,
    /// With --project: units, scales and time zones of columns kept outside it, a JSON or YAML
    /// object such as {"orders.amount": {"unit": "EUR"}}.
    #[arg(long, value_name = "FILE", requires = "project")]
    column_attributes: Option<PathBuf>,
    /// With --project: a folder of Markdown docs that describe tables, their keys and columns;
    /// repeatable.
    #[arg(long, value_name = "DIR", requires = "project")]
    docs: Vec<PathBuf>,
    /// A folder of saved data profiles (`data-profile --save`): they say which keys repeat.
    #[arg(long, value_name = "DIR")]
    profiles: Option<PathBuf>,
}

impl TableKnowledgeArgs {
    pub(crate) fn inputs(self) -> kumosql_api::McpCallInputs {
        kumosql_api::McpCallInputs {
            assume_grain: self.assume_grain,
            column_attributes: self.column_attributes,
            docs: self.docs,
            profiles_dir: self.profiles,
            ..Default::default()
        }
    }
}

/// `--base-compiled` and `--head-compiled` (also `--compiled`) of `ci-check`.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct SnapshotGraphArgs {
    /// Compiled Dataform graph (dataform compile --json) of BASE.
    #[arg(long, value_name = "FILE")]
    pub(crate) base_compiled: Option<PathBuf>,
    /// Compiled Dataform graph (dataform compile --json) of HEAD (also --compiled).
    #[arg(long, visible_alias = "compiled", value_name = "FILE")]
    pub(crate) head_compiled: Option<PathBuf>,
}

/// `--schema` of the commands that prove a pair of queries.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct SchemaArg {
    /// Table schema file (column names and types) the proofs may use, or - for stdin.
    #[arg(long, value_name = "FILE")]
    pub(crate) schema: Option<PathBuf>,
}

/// `--schema` of `rewrite`, which `schema` of kumosql.yaml fills in (`config_args`).
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct ConfigSchemaArg {
    /// Table schema file (column names and types) the proofs may use, or - for stdin. Same
    /// formats as `prove --schema`. Defaults to `schema` of kumosql.yaml.
    #[arg(long, value_name = "FILE")]
    pub(crate) schema: Option<PathBuf>,
}

/// `--same-tie-breaking`, for the commands that compare two queries.
#[derive(Args, Debug, Clone, Copy, Default)]
pub(crate) struct TieArgs {
    /// Assume ties are broken the same way in both queries.
    #[arg(long)]
    pub(crate) same_tie_breaking: bool,
}

/// `--same-tie-breaking` of the commands that prove an edit: `rewrite`, `minimize`, `reduce`,
/// `verify`, `apply-plan`, `plan-refactor` and `consolidate`.
#[derive(Args, Debug, Clone, Copy, Default)]
pub(crate) struct EditTieArgs {
    /// Assume rows that tie on an ordering are broken the same way before and after (also
    /// implied by --admit execution). An edit that leaves every tie-dependent window and LIMIT as
    /// it was may then be proven, and lists the assumption; one that changes such a clause is
    /// not.
    #[arg(long = "same-tie-breaking")]
    pub(crate) same_tie_breaking: bool,
}

/// `--search-trials`, `--search-rows` and `--search-seed`, for the commands that look for a
/// database on which two queries differ.
#[derive(Args, Debug, Clone, Copy, Default)]
pub(crate) struct SearchArgs {
    /// How many generated databases the counterexample search tries (1 to 100000; default 300).
    /// Raising a bound can turn unknown into a counterexample, never into a proof.
    #[arg(long, value_name = "N")]
    search_trials: Option<usize>,
    /// The most rows the search puts in one table (1 to 50; default 3).
    #[arg(long, value_name = "N")]
    search_rows: Option<usize>,
    /// The seed of the search: the same seed tries the same databases.
    #[arg(long, value_name = "N")]
    search_seed: Option<u64>,
}

impl SearchArgs {
    pub(crate) fn bounds(self) -> kumosql_api::SearchBounds {
        let Self {
            search_trials,
            search_rows,
            search_seed,
        } = self;
        kumosql_api::SearchBounds {
            trials: search_trials,
            rows: search_rows,
            seed: search_seed,
        }
    }
}

/// `--congruence` of `rewrite`.
#[derive(Args, Debug, Clone, Copy, Default)]
pub(crate) struct RewriteCongruenceArg {
    /// When the whole-query proof of a rule step fails, prove each changed subtree (a CTE body,
    /// derived table or set-operation branch) and require the rest to be identical.
    #[arg(long)]
    pub(crate) congruence: bool,
}

/// `--congruence` and `--shared-choice`.
#[derive(Args, Debug, Clone, Copy, Default)]
pub(crate) struct CongruenceArgs {
    /// Prove by congruence too: each changed subtree (a CTE body, derived table or
    /// set-operation branch) with an identical context.
    #[arg(long)]
    pub(crate) congruence: bool,
    /// With --congruence: state that the engine makes the same arbitrary choice for identical
    /// inputs, so an unchanged tie-dependent clause does not block the proof. No --admit
    /// category authorizes this: a proof that rests on it is reported and never admitted.
    #[arg(long, requires = "congruence")]
    pub(crate) shared_choice: bool,
}

impl CongruenceArgs {
    pub(crate) fn options(self) -> kumosql_api::CongruenceArgs {
        let Self {
            congruence,
            shared_choice,
        } = self;
        kumosql_api::CongruenceArgs {
            congruence,
            shared_choice,
        }
    }
}

/// `--admit` of the commands that edit or re-prove a project: `minimize`, `reduce`, `verify`,
/// `apply-plan`, `plan-refactor` and `shared-models`.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct EditAdmitArgs {
    /// Assumption categories a kept step may rest on, comma-separated: universal (runtime
    /// errors are not modeled), data (the unique keys and NOT NULL columns the project's
    /// assertions and declarations state, stand-in contracts where the command takes them, and that the two sides of a USING join
    /// have one type where --schema does not declare both) and execution (deterministic
    /// routines, float aggregation order, same tie-breaking, exact arithmetic, and
    /// stable_query). With execution, tables whose only nondeterminism is stable-per-query
    /// calls (CURRENT_DATE, CURRENT_DATETIME, CURRENT_TIME, CURRENT_TIMESTAMP, SESSION_USER,
    /// CURRENT_USER) may be rewritten, and every proof that relies on them lists the
    /// stable_query assumption (one value per run, shared by both sides). RAND, GENERATE_UUID,
    /// TABLESAMPLE, ANY_VALUE, unordered ARRAY_AGG/STRING_AGG, APPROX_* and LIMIT stay
    /// refused. user is refused. Default: none.
    #[arg(long, value_name = "CATEGORIES")]
    pub(crate) admit: Option<String>,
}

impl EditAdmitArgs {
    pub(crate) fn categories(&self) -> Result<kumosql_api::CategorySet, CliError> {
        let Self { admit } = self;
        kumosql_api::project_edit_admission(admit.as_deref())
    }
}

/// `--admit` of `rewrite`.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct RewriteAdmitArgs {
    /// Assumption categories a kept step may rest on, comma-separated, as for `minimize`:
    /// universal (runtime errors are not modeled), data (declared keys, NOT NULL and foreign
    /// keys of --schema, and that the two sides of a USING join have one type where --schema
    /// does not declare both) and execution (deterministic routines, float aggregation order, same
    /// tie-breaking, exact arithmetic, stable_query). user is refused. Default: none. A
    /// rewrite that is found but not admitted is reported under `unadmitted`, never as `sql`.
    #[arg(long, value_name = "CATEGORIES")]
    admit: Option<String>,
}

impl RewriteAdmitArgs {
    pub(crate) fn categories(&self) -> Result<kumosql_api::CategorySet, CliError> {
        let Self { admit } = self;
        kumosql_api::project_edit_admission(admit.as_deref())
    }
}

/// What `query-containment` may admit.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct ContainmentArgs {
    /// Rely on the containment by column position. It compares neither output names nor types,
    /// so no containment is admitted (`admission.permitted`) without this.
    #[arg(long)]
    columns_by_position: bool,
    /// Contract manifest (JSON or YAML) or saved facts report (the format of `prove
    /// --contracts`). Its facts authorize the proofs that rest on them.
    #[arg(long, value_name = "FILE")]
    contracts: Option<PathBuf>,
    /// Assumption categories a containment may rest on, comma-separated: universal (runtime
    /// errors are not modeled) and data (declared keys and NOT NULL columns). Default: none.
    #[arg(long, value_name = "CATEGORIES")]
    admit: Option<String>,
    #[command(flatten)]
    search: SearchArgs,
    #[command(flatten)]
    rows: CounterexampleArg,
}

/// `--counterexample` of `prove` and `query-containment`.
#[derive(Args, Debug, Clone, Copy, Default)]
struct CounterexampleArg {
    /// When a difference is found, print the rows that show it as `counterexample`. They can
    /// hold literals of both queries, so they are left out by default.
    #[arg(long)]
    counterexample: bool,
}

impl ContainmentArgs {
    pub(crate) fn terms(self) -> Result<kumosql_api::ContainmentTerms, CliError> {
        let Self {
            columns_by_position,
            contracts,
            admit,
            search,
            rows,
        } = self;
        Ok(kumosql_api::ContainmentTerms {
            columns_by_position,
            contracts,
            admit: kumosql_api::project_edit_admission(admit.as_deref())?,
            search: search.bounds(),
            counterexample: rows.counterexample,
        })
    }
}

/// `--admit` of `model-reuse`.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct ReuseAdmitArgs {
    /// Assumption categories to admit, comma-separated: universal (accept a proof that holds
    /// wherever both sides succeed) and data (authorize every declared key and NOT NULL
    /// column). Enabled assertions are assumed to pass whatever this says, unless
    /// --strict-admission.
    #[arg(long, value_name = "CATEGORIES")]
    pub(crate) admit: Option<String>,
}

/// `--admit` of `consolidate`.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct FoldAdmitArgs {
    /// Assumption categories to admit, comma-separated: universal (accept a proof that holds
    /// wherever both sides succeed), data (authorize every declared key and NOT NULL column)
    /// and execution (stable-per-query calls such as CURRENT_DATE() and float aggregation
    /// order, as reduce admits them; the premise is listed in assumptions). Enabled assertions
    /// are assumed to pass whatever this says, unless --strict-admission.
    #[arg(long, value_name = "CATEGORIES")]
    pub(crate) admit: Option<String>,
}

/// `--admit` of `optimize`.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct OptimizeAdmitArgs {
    /// Assumption categories a rewrite may rest on, comma-separated, as for `rewrite`:
    /// universal and data. Declaring --facts or --contracts admits data. Default: none.
    #[arg(long, value_name = "CATEGORIES")]
    admit: Option<String>,
}

impl OptimizeAdmitArgs {
    pub(crate) fn categories(&self) -> Result<kumosql_api::CategorySet, CliError> {
        let Self { admit } = self;
        kumosql_api::project_edit_admission(admit.as_deref())
    }
}

/// `--shared-choice` of `prove-backend`, whose congruence prover is `--backend congruence`.
#[derive(Args, Debug, Clone, Copy, Default)]
pub(crate) struct BackendSharedChoiceArg {
    /// congruence: assume that an unchanged arbitrary choice picks the same rows in both.
    #[arg(long)]
    pub(crate) shared_choice: bool,
}

/// How `prove` reads its two texts, and what else it may use.
#[derive(Args, Debug, Default)]
pub(crate) struct ProveTermsArgs {
    /// Compare scripts, INSERT, MERGE, CREATE and other statements, or whole SQLX files with
    /// their blocks, one statement at a time.
    #[arg(long)]
    statements: bool,
    /// JSON file (or - for stdin) mapping table names to unique_keys, not_null, not_nan and
    /// functional_dependencies, as for `ties`. A proof that uses a fact is conditional;
    /// --admit data accepts it.
    #[arg(long, value_name = "FILE", conflicts_with = "facts_json")]
    facts: Option<PathBuf>,
    /// The facts of --facts as inline JSON.
    #[arg(long, value_name = "JSON", allow_hyphen_values = true)]
    facts_json: Option<String>,
    /// Judge --contracts at this Unix timestamp in seconds. A contract with an `expires_at` is
    /// used only when this is given and is before it.
    #[arg(long, value_name = "SECONDS", requires = "contracts")]
    now: Option<i64>,
    #[command(flatten)]
    rows: CounterexampleArg,
}

impl ProveTermsArgs {
    pub(crate) fn reads_stdin(&self) -> bool {
        self.facts.as_deref() == Some(std::path::Path::new("-"))
    }

    /// `used`: standard input is already one of the queries.
    pub(crate) fn read(self, used: bool) -> Result<kumosql_api::ProveTerms, CliError> {
        if used && self.reads_stdin() {
            return Err(CliError::new(
                kumosql_api::ErrorKind::BadArguments,
                "only one input may use stdin",
            ));
        }
        let Self {
            statements,
            facts,
            facts_json,
            now,
            rows,
        } = self;
        let role = "table facts JSON";
        let facts = crate::parity_core_args::resolve_json_input(facts, facts_json, role)?;
        Ok(kumosql_api::ProveTerms {
            statements,
            facts,
            now,
            counterexample: rows.counterexample,
        })
    }
}

/// What the caller vouches for in a contract manifest (`contracts-admit`, `facts-propagate`,
/// `contracts-withdraw`).
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct ContractEvidenceArgs {
    /// Judge the contracts on this table snapshot: a check recorded on another one does not
    /// count. `--policy snapshot` needs it.
    #[arg(long, value_name = "ID")]
    snapshot: Option<String>,
    /// BigQuery really enforces this contract (`enforcement: enforced` in the file): its label,
    /// its fact id, or all; repeatable. Without this it is only a claim.
    #[arg(long, value_name = "CONTRACT")]
    trust_enforcement: Vec<String>,
    /// The passed checks that the file records for this contract really ran, no later than
    /// --now: its label, its fact id, or all; repeatable. Without this they are only claims.
    #[arg(long, value_name = "CONTRACT", requires = "now")]
    trust_checks: Vec<String>,
}

impl ContractEvidenceArgs {
    pub(crate) fn evidence(self) -> kumosql_api::ContractEvidence {
        let Self {
            snapshot,
            trust_enforcement,
            trust_checks,
        } = self;
        kumosql_api::ContractEvidence {
            snapshot,
            trust_enforcement,
            trust_checks,
        }
    }
}

/// Which assumptions a proof may rest on for admission (`admission_permitted`).
#[derive(Args, Debug, Default)]
pub(crate) struct AdmissionArgs {
    /// Assumption categories to admit, comma-separated: universal (runtime errors are not
    /// modeled), execution (deterministic functions, same tie-breaking, exact arithmetic),
    /// data (declared columns, keys, NOT NULL, foreign keys, the types of USING join columns) and
    /// user (anything unclassified).
    /// Default: none.
    #[arg(long, value_name = "CATEGORIES")]
    admit: Option<String>,
    /// What to do with data assumptions when data is not admitted: refuse (default), authorize or
    /// require_check_sql (refuse until the generated check SQL has been run, then re-run with
    /// --admit data).
    #[arg(long, value_name = "RULE")]
    data: Option<String>,
}

impl AdmissionArgs {
    pub(crate) fn policy(&self) -> Result<kumosql_api::AssumptionPolicy, CliError> {
        let Self { admit, data } = self;
        kumosql_api::admission_policy(admit.as_deref(), data.as_deref())
    }
}

/// What a project refactor (`reduce`, `verify`, `apply-plan`, `consolidate`, `model-reuse`) lets
/// its proofs rest on. By default the enabled, retained assertions are assumed to pass.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct RefactorAdmissionArgs {
    /// Declared facts: refuse (assume nothing), authorize (every declared fact) or
    /// require_check_sql (assume nothing and give the read-only check of each fact a proof would
    /// need). Default: assume the enabled assertions pass and admit the facts they state.
    #[arg(long, value_name = "RULE")]
    pub(crate) data: Option<String>,
    /// A local contract manifest (kumosql/contracts/v1) or saved `kumosql facts` report: a fact
    /// it records a failed check of is never used. For model-reuse and prove-models its enabled
    /// assertion contracts are also assertions assumed to pass.
    #[arg(long, value_name = "FILE")]
    pub(crate) contracts: Option<PathBuf>,
    /// Assume nothing: accept only unconditional proofs (also `refactor_admission: strict` in
    /// kumosql.yaml).
    #[arg(
        long = "strict-admission",
        visible_alias = "no-assume-assertions",
        conflicts_with = "assume_assertions"
    )]
    pub(crate) strict_admission: bool,
    /// Assume the enabled, retained assertions pass (the default; overrides
    /// `refactor_admission: strict` in kumosql.yaml).
    #[arg(long = "assume-assertions")]
    pub(crate) assume_assertions: bool,
}

/// What `plan-refactor` lets its proofs rest on. Nothing by default: a stage goes into the plan
/// only when it is proved without assuming any assertion.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct PlanAdmissionArgs {
    /// Assume the enabled, retained assertions pass, as `apply-plan` does by default: a stage may
    /// rest on the facts they state.
    #[arg(long = "assume-assertions")]
    pub(crate) assume_assertions: bool,
    /// Declared facts: refuse (assume nothing, the default), authorize (every declared fact) or
    /// require_check_sql (assume nothing and give the read-only check of each fact a proof would
    /// need).
    #[arg(long, value_name = "RULE")]
    pub(crate) data: Option<String>,
    /// A local contract manifest (kumosql/contracts/v1) or saved `kumosql facts` report: a fact
    /// it records a failed check of is never used.
    #[arg(long, value_name = "FILE")]
    pub(crate) contracts: Option<PathBuf>,
}

impl PlanAdmissionArgs {
    /// The policy, given whether `--admit` authorizes declared facts.
    pub(crate) fn admission(self, admits_data: bool) -> RefactorAdmission {
        let authorizes = self.data.as_deref().map(str::trim) == Some("authorize");
        RefactorAdmission {
            data: self.data,
            contracts: self.contracts,
            ..RefactorAdmission::without_assumed_assertions(
                admits_data || authorizes || self.assume_assertions,
            )
        }
    }
}

impl RefactorAdmissionArgs {
    /// The policy; `admit` is the `--admit` of consolidate and prove-models (universal, data,
    /// execution) and model-reuse (universal, data); reduce, verify and apply-plan pass theirs through their
    /// keep arguments.
    pub(crate) fn admission(self, admit: Option<String>) -> RefactorAdmission {
        let Self {
            data,
            contracts,
            strict_admission,
            assume_assertions,
        } = self;
        RefactorAdmission {
            assume_assertions: assume_assertions || !strict_admission,
            admit,
            data,
            contracts,
        }
    }
}
