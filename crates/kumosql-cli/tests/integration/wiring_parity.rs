//! Wiring parity: the options sibling commands share (`--admit`, `--same-tie-breaking`,
//! `--congruence`, `--shared-choice`, `--schema`, `--compiled`) against every command of the
//! binary.
//!
//! * [`PROVING`]: the commands that take a proof option. Each of their six cells says how the
//!   option is shown to reach the engine, or why the command does not take it.
//! * [`OTHERS`]: every other command, with the shared inputs it takes. A proof option on one of
//!   them fails: it then needs a full row. Their inputs are classified, not proven wired.
//!
//! The command and flag lists come from `--help`, so a new command, a new or dropped shared flag
//! and a stale row all fail. A [`Cell::Shown`] cell runs here: the binary without and with the
//! option. A [`Cell::Tested`] cell names the test of this target that does that.
//! Synthetic `shop` projects, offline.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use serde_json::{json, Value};

use crate::{
    analysis_options, architectural_plans, assumption_policy, call_and_proof_options, commands,
    compiled_input, parity_analysis, proof_project, prove_models, refactor_admission,
    reuse_side_lookups, rewrite_admit, rewrite_inputs, shared_flags, stand_in_moves, tie_breaking,
};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

/// The shared options, in the order of the cells of a [`PROVING`] row, with the flags that spell
/// each one.
const OPTIONS: [(&str, &[&str]); 6] = [
    ("--admit", &["--admit"]),
    ("--same-tie-breaking", &["--same-tie-breaking"]),
    ("--congruence", &["--congruence"]),
    ("--shared-choice", &["--shared-choice"]),
    ("--schema", &["--schema"]),
    (
        "--compiled",
        &[
            "--compiled",
            "--compiled-graph",
            "--base-compiled",
            "--head-compiled",
            "--compare-compiled",
        ],
    ),
];

/// The options of [`OPTIONS`] that are inputs; the others change what a proof may rest on.
const INPUTS: [&str; 2] = ["--schema", "--compiled"];

/// One command run without the option and once with it. Both runs print a JSON document; the
/// value at `at` (`null` when absent) holds `without` in the first, and `with` in the second and
/// not in the first.
struct Case {
    args: &'static [&'static str],
    flags: &'static [&'static str],
    at: &'static str,
    without: &'static str,
    with: &'static str,
}

enum Cell {
    /// Shown by this module.
    Shown(Case),
    /// Shown by the named test.
    Tested(fn()),
    /// The command does not take the option, for this reason.
    Absent(&'static str),
}

use Cell::{Absent, Shown, Tested};

const fn case(
    args: &'static [&'static str],
    flags: &'static [&'static str],
    at: &'static str,
    without: &'static str,
    with: &'static str,
) -> Cell {
    Shown(Case {
        args,
        flags,
        at,
        without,
        with,
    })
}

/// An unreadable `--compiled` graph is refused by the project loader: the flag reaches the
/// engine's project input. It does not show what the command makes of a good graph.
const fn graph_is_loaded(args: &'static [&'static str]) -> Cell {
    case(
        args,
        &["--compiled", "bad.json"],
        "/error/message",
        "null",
        "--compiled bad.json",
    )
}

// Pairs of queries. Each is proved (or admitted) only with the option under test.

/// Unqualified columns over a join: the prover must be told which table has which.
const BARE: &str = "SELECT amount, region FROM shop.orders AS o JOIN shop.customers AS c \
                    ON o.customer = c.customer";
const QUALIFIED: &str = "SELECT o.amount, c.region FROM shop.orders AS o JOIN shop.customers AS c \
                         ON o.customer = c.customer";
/// A division may fail at run time, which `universal` admits.
const DIVIDE: &str = "SELECT a / b AS r FROM shop.orders WHERE b <> 0";
const DIVIDE_NESTED: &str = "SELECT r FROM (SELECT a / b AS r, b FROM shop.orders) WHERE b <> 0";
/// `ORDER BY` inside the array subquery leaves ties to the engine.
const TIED: &str = "SELECT account_id, ARRAY(SELECT AS STRUCT tag FROM UNNEST(tags) tag \
                    ORDER BY tag) AS t FROM shop.orders";
const TIED_ALIASED: &str = "SELECT account_id, ARRAY(SELECT AS STRUCT tag FROM UNNEST(tags) tag \
                            ORDER BY tag) AS t FROM shop.orders AS o2";
/// One changed CTE beside a tie-dependent one: only congruence with `--shared-choice` proves it.
const BESIDE_TIE: &str = "WITH x AS (SELECT account_id, ARRAY(SELECT AS STRUCT tag FROM \
    UNNEST(tags) tag ORDER BY tag) AS t FROM shop.orders), spend AS (SELECT account_id, total \
    FROM (SELECT account_id, total FROM shop.totals) AS w WHERE TRUE) SELECT x.account_id, x.t, \
    spend.total FROM x LEFT JOIN spend USING (account_id)";
const BESIDE_TIE_PLAIN: &str = "WITH x AS (SELECT account_id, ARRAY(SELECT AS STRUCT tag FROM \
    UNNEST(tags) tag ORDER BY tag) AS t FROM shop.orders), spend AS (SELECT account_id, total \
    FROM shop.totals) SELECT x.account_id, x.t, spend.total FROM x LEFT JOIN spend USING \
    (account_id)";

/// A trivial predicate in an aggregating CTE that a correlated subquery reads: the whole-query
/// proof fails on the subquery, and congruence proves the changed CTE.
const TRIVIAL_IN_CTE: &str = "WITH a AS (SELECT id, SUM(v) AS v FROM shop.o WHERE TRUE AND \
    (v > 0 OR FALSE) GROUP BY id HAVING TRUE) SELECT p.id, (SELECT MAX(v) FROM a WHERE a.id < \
    p.id) AS m FROM shop.p AS p";

/// The same unqualified columns, under a projection that `optimize` can merge.
const NESTED_BARE: &str = "SELECT amount FROM (SELECT amount, region FROM shop.orders AS o JOIN \
                           shop.customers AS c ON o.customer = c.customer) AS q";

const SCHEMA: &[&str] = &["--schema", "schema.sql"];
const GRAPH: &[&str] = &["--compiled", "graph.json"];
const CUBES: [&str; 6] = [
    "plan-refactor",
    "cubes",
    "--keep",
    "by_store",
    "--keep",
    "by_customer",
];

const NO_TIE_SETTING: &str = "its engine options have no same_tie_breaking setting";
const NO_CONGRUENCE_ROUTE: &str = "its engine call has no congruence route";
const NO_PROJECT: &str = "it loads no project";
const REPORTS_ONLY: &str = "it applies no admission policy: it reports what an answer assumes";

struct Row {
    command: &'static str,
    /// In the order of [`OPTIONS`].
    cells: [Cell; 6],
}

const PROVING: &[Row] = &[
    Row {
        command: "prove",
        cells: [
            Tested(assumption_policy::the_policy_flags_decide_admission_and_name_the_rule),
            Tested(commands::query_comparisons_keep_direction_multiplicity_and_tie_assumptions),
            Absent(NO_CONGRUENCE_ROUTE),
            Absent(NO_CONGRUENCE_ROUTE),
            case(&["prove", BARE, QUALIFIED], SCHEMA, "/status", "unknown", "proven"),
            Tested(proof_project::a_compiled_graph_states_the_columns_of_a_star),
        ],
    },
    Row {
        command: "query-containment",
        cells: [
            Tested(call_and_proof_options::a_containment_is_admitted_only_on_the_terms_the_caller_states),
            Tested(commands::query_comparisons_keep_direction_multiplicity_and_tie_assumptions),
            Absent("containment is not an equivalence, which is what congruence proves"),
            Absent("containment is not an equivalence, which is what congruence proves"),
            Tested(shared_flags::query_containment_reads_a_schema),
            Tested(proof_project::a_compiled_graph_states_the_columns_of_a_star),
        ],
    },
    Row {
        command: "semantic-parity",
        cells: [
            case(
                &["semantic-parity", DIVIDE, DIVIDE_NESTED],
                &["--admit", "universal"],
                "/admission_permitted",
                "false",
                "true",
            ),
            case(
                &["semantic-parity", TIED, TIED_ALIASED],
                &["--same-tie-breaking"],
                "/proof_status",
                "unknown",
                "proven",
            ),
            case(
                &["semantic-parity", BESIDE_TIE, BESIDE_TIE_PLAIN],
                &["--congruence", "--shared-choice"],
                "/proof_status",
                "unknown",
                "proven",
            ),
            case(
                &["semantic-parity", BESIDE_TIE, BESIDE_TIE_PLAIN, "--congruence"],
                &["--shared-choice"],
                "/proof_status",
                "unknown",
                "proven",
            ),
            case(
                &["semantic-parity", BARE, QUALIFIED],
                SCHEMA,
                "/proof_status",
                "unknown",
                "proven",
            ),
            case(
                &["semantic-parity", "--project", "helper", "--model", "report", "--replaces", "mid"],
                GRAPH,
                "/error/message",
                "cannot be resolved without compiling",
                "null",
            ),
        ],
    },
    Row {
        command: "rewrite",
        cells: [
            Tested(rewrite_admit::admit_universal_makes_the_same_sql_the_proven_output),
            Tested(tie_breaking::rewrite_takes_the_tie_premise),
            case(
                &["rewrite", TRIVIAL_IN_CTE, "--rule", "remove_trivial_predicates"],
                &["--congruence"],
                "/unadmitted/status",
                "unproven",
                "not_admitted",
            ),
            Absent("a rewrite keeps admitted steps only, and a proof resting on a shared choice is never admitted"),
            Tested(rewrite_inputs::schema_flag_stdin_and_config_file_all_reach_the_prover),
            Tested(proof_project::a_compiled_graph_states_the_columns_of_a_star),
        ],
    },
    Row {
        command: "model-reuse",
        cells: [
            Tested(reuse_side_lookups::a_side_table_with_one_row_per_key_is_reused),
            Absent(NO_TIE_SETTING),
            Absent("its options have no congruence setting"),
            Absent("its options have no congruence setting"),
            case(&["model-reuse", BARE, QUALIFIED], SCHEMA, "/status", "no_rewrite", "rewritten"),
            Absent(NO_PROJECT),
        ],
    },
    Row {
        command: "minimize",
        cells: [
            Tested(parity_analysis::admit_execution_lets_minimize_rely_on_stable_calls_and_bad_categories_are_refused),
            Tested(tie_breaking::minimize_takes_the_tie_premise),
            Tested(shared_flags::congruence_reaches_minimize),
            Tested(shared_flags::congruence_reaches_minimize),
            case(
                &["minimize", "tables.json", "--protect", "report"],
                SCHEMA,
                "/column_sources/declared",
                "0",
                "1",
            ),
            Tested(parity_analysis::minimize_takes_a_compiled_graph_and_counts_where_the_columns_came_from),
        ],
    },
    Row {
        command: "reduce",
        cells: [
            Tested(stand_in_moves::reduce_moves_the_reader_only_with_data_admission),
            Tested(tie_breaking::reduce_folds_above_an_untouched_window_only_with_the_premise),
            Tested(shared_flags::congruence_reaches_reduce),
            Tested(shared_flags::congruence_reaches_reduce),
            case(
                &["reduce", "joined/base", "--keep", "report"],
                SCHEMA,
                "/column_sources/declared",
                "0",
                "2",
            ),
            case(
                &["reduce", "helper", "--keep", "report"],
                GRAPH,
                "/column_sources/compiled",
                "0",
                "1",
            ),
        ],
    },
    Row {
        command: "verify",
        cells: [
            Tested(stand_in_moves::verify_proves_a_moved_reader_with_the_data_assumption),
            Tested(tie_breaking::verify_proves_an_edit_beside_an_untouched_window_and_states_the_premise),
            Tested(shared_flags::congruence_reaches_verify_and_apply_plan),
            Tested(shared_flags::congruence_reaches_verify_and_apply_plan),
            case(
                &["verify", "--base", "joined/base", "--head", "joined/head", "--keep", "report"],
                SCHEMA,
                "/verified",
                "false",
                "true",
            ),
            graph_is_loaded(&[
                "verify", "--base", "joined/base", "--head", "joined/head", "--keep", "report",
            ]),
        ],
    },
    Row {
        command: "apply-plan",
        cells: [
            Tested(architectural_plans::apply_plan_refuses_a_stand_in_without_data_admission_and_prints_its_check_sql),
            Tested(tie_breaking::apply_plan_takes_the_tie_premise),
            Tested(shared_flags::congruence_reaches_verify_and_apply_plan),
            Tested(shared_flags::congruence_reaches_verify_and_apply_plan),
            case(
                &["apply-plan", "joined/base", "--plan", "edit.json"],
                SCHEMA,
                "/verified",
                "false",
                "true",
            ),
            graph_is_loaded(&["apply-plan", "joined/base", "--plan", "edit.json"]),
        ],
    },
    Row {
        command: "plan-refactor",
        cells: [
            case(
                &[CUBES[0], CUBES[1], CUBES[2], CUBES[3], CUBES[4], CUBES[5], "--schema", "schema.sql"],
                &["--admit", "universal"],
                "/changed_files",
                "[]",
                "definitions/shared_1.sqlx",
            ),
            Tested(stand_in_moves::plan_refactor_takes_the_tie_premise),
            Tested(stand_in_moves::plan_refactor_takes_congruence_and_shared_choice),
            Tested(stand_in_moves::plan_refactor_takes_congruence_and_shared_choice),
            case(
                &[CUBES[0], CUBES[1], CUBES[2], CUBES[3], CUBES[4], CUBES[5], "--admit", "universal"],
                SCHEMA,
                "/changed_files",
                "[]",
                "definitions/shared_1.sqlx",
            ),
            graph_is_loaded(&CUBES),
        ],
    },
    Row {
        command: "consolidate",
        cells: [
            Tested(refactor_admission::consolidate_admit_execution_lists_the_stable_query_premise),
            Tested(tie_breaking::consolidate_takes_the_tie_premise),
            Absent("a fold adds WITH tables, so the two queries never share the identical context congruence needs; its proof options turn it off"),
            Absent("a fold adds WITH tables, so the two queries never share the identical context congruence needs; its proof options turn it off"),
            case(
                &["consolidate", "star", "--table", "mid", "--target", "report"],
                SCHEMA,
                "/assumptions",
                "runtime errors",
                "exactly its declared columns",
            ),
            case(
                &["consolidate", "helper", "--table", "mid", "--target", "report"],
                GRAPH,
                "/error/message",
                "opaque_query",
                "null",
            ),
        ],
    },
    Row {
        command: "prove-models",
        cells: [
            Tested(prove_models::admit_execution_accepts_one_date_for_both_models),
            Tested(prove_models::ties_and_limits_are_assumed_alike_only_when_the_caller_says_so),
            Tested(prove_models::congruence_proves_an_edit_beside_a_tie_only_with_the_shared_choice),
            Tested(prove_models::congruence_proves_an_edit_beside_a_tie_only_with_the_shared_choice),
            Tested(prove_models::a_schema_that_leaves_out_the_project_still_lists_the_source_columns),
            Tested(prove_models::a_compiled_graph_supplies_the_sql_a_helper_hides),
        ],
    },
    Row {
        command: "optimize",
        cells: [
            case(
                &["optimize", DIVIDE_NESTED],
                &["--admit", "universal"],
                "/changed",
                "false",
                "true",
            ),
            Absent(NO_TIE_SETTING),
            Absent(NO_CONGRUENCE_ROUTE),
            Absent(NO_CONGRUENCE_ROUTE),
            case(&["optimize", NESTED_BARE], SCHEMA, "/changed", "false", "true"),
            Tested(proof_project::a_compiled_graph_states_the_columns_of_a_star),
        ],
    },
    Row {
        command: "difference",
        cells: [
            Absent(REPORTS_ONLY),
            case(
                &["difference", TIED, TIED_ALIASED],
                &["--same-tie-breaking"],
                "/status",
                "not_found",
                "equivalent",
            ),
            Absent(NO_CONGRUENCE_ROUTE),
            Absent(NO_CONGRUENCE_ROUTE),
            case(
                &["difference", BARE, QUALIFIED],
                SCHEMA,
                "/status",
                "not_found",
                "equivalent",
            ),
            Tested(proof_project::a_compiled_graph_states_the_columns_of_a_star),
        ],
    },
    Row {
        command: "prove-backend",
        cells: [
            Absent(REPORTS_ONLY),
            case(
                &["prove-backend", TIED, TIED_ALIASED],
                &["--same-tie-breaking"],
                "/status",
                "unknown",
                "proven",
            ),
            Absent("`--backend congruence` selects that prover"),
            case(
                &["prove-backend", BESIDE_TIE, BESIDE_TIE_PLAIN, "--backend", "congruence"],
                &["--shared-choice"],
                "/status",
                "unknown",
                "proven",
            ),
            case(
                &["prove-backend", BARE, QUALIFIED],
                SCHEMA,
                "/status",
                "unknown",
                "proven",
            ),
            Tested(proof_project::a_compiled_graph_states_the_columns_of_a_star),
        ],
    },
    Row {
        command: "shared-models",
        cells: [
            Tested(analysis_options::shared_models_can_admit_and_explain_near_duplicates),
            Absent("a superset is a new model, not an edit of one: no window of it is unchanged"),
            Absent(NO_CONGRUENCE_ROUTE),
            Absent(NO_CONGRUENCE_ROUTE),
            case(
                &["shared-models", "near", "--near-duplicates"],
                &["--schema", "near.sql"],
                "/near_duplicate_groups/0/status",
                "\"unproven\"",
                "\"proven\"",
            ),
            Tested(compiled_input::every_project_command_accepts_the_graph_and_counts_actions),
        ],
    },
];

/// Second spellings of an option that a row's one cell does not run.
const SECOND_SPELLINGS: &[(&str, Cell)] = &[(
    "verify",
    case(
        &[
            "verify",
            "--base",
            "joined/base",
            "--head",
            "joined/head",
            "--keep",
            "report",
        ],
        &["--head-compiled", "bad.json"],
        "/error/message",
        "null",
        "bad.json must be a Dataform JSON graph",
    ),
)];

/// Every other command of the binary, with the shared inputs it takes. None takes one of the four
/// proof options, so none of their inputs is run here.
const OTHERS: &[(&str, &[&str])] = &[
    ("actions", &["--schema", "--compiled"]),
    ("malloy resolve", &["--schema"]),
    ("check-malloy", &["--schema", "--compiled"]),
    ("transforms", &["--schema", "--compiled"]),
    ("untangle", &["--schema", "--compiled"]),
    ("serve", &["--schema", "--compiled"]),
    ("containment", &["--schema"]),
    ("fix", &["--schema"]),
    ("format", &[]),
    #[cfg(feature = "lsp")]
    ("lsp", &[]),
    ("replay", &["--schema"]),
    ("check", &["--schema", "--compiled"]),
    ("lineage", &["--schema", "--compiled"]),
    ("assets", &[]),
    ("change-report", &["--schema", "--compiled"]),
    ("mcp serve", &["--schema", "--compiled"]),
    ("mcp tools", &[]),
    ("mcp call", &["--schema", "--compiled"]),
    ("catalog import", &[]),
    ("catalog check", &["--schema", "--compiled"]),
    ("catalog export", &[]),
    ("table-profile", &["--schema", "--compiled"]),
    ("duplicates", &["--schema", "--compiled"]),
    ("overlap", &["--schema", "--compiled"]),
    ("rollups", &["--schema", "--compiled"]),
    ("view-candidates", &["--schema", "--compiled"]),
    ("reconcile-sql", &["--schema"]),
    ("fingerprint-sql", &["--schema", "--compiled"]),
    ("key-check-sql", &["--schema"]),
    ("join-order", &[]),
    ("incremental", &["--schema", "--compiled"]),
    ("ci-check", &["--schema", "--compiled"]),
    ("advisor", &["--schema", "--compiled"]),
    ("metric-definition", &["--schema", "--compiled"]),
    ("metric-diff", &["--schema", "--compiled"]),
    ("metric-candidates", &["--schema", "--compiled"]),
    ("metric-proof", &["--schema", "--compiled"]),
    ("duplicate-drift", &["--schema", "--compiled"]),
    ("job-lineage-compare", &["--schema", "--compiled"]),
    ("suggest-tests", &["--schema", "--compiled"]),
    ("shared-core", &["--schema", "--compiled"]),
    ("metrics consistency", &["--schema", "--compiled"]),
    ("metrics acknowledge", &["--schema", "--compiled"]),
    ("baseline write", &["--schema", "--compiled"]),
    ("baseline update", &["--schema", "--compiled"]),
    ("facts", &["--schema", "--compiled"]),
    ("assertions", &["--schema", "--compiled"]),
    ("checks", &["--schema"]),
    ("to-sqlx", &["--compiled"]),
    ("business-checks", &[]),
    ("cube-plan", &["--schema", "--compiled"]),
    ("infer-schema", &["--schema", "--compiled"]),
    ("repeated-work", &["--schema", "--compiled"]),
    ("usage", &[]),
    ("capabilities", &[]),
    ("cache clear", &[]),
    ("sql-complexity", &[]),
    ("sql-validate", &[]),
    ("sql-script", &[]),
    ("translate-duckdb", &[]),
    ("eval", &[]),
    ("facts-propagate", &["--schema", "--compiled"]),
    ("contracts-admit", &["--schema"]),
    ("simplify-fd", &["--schema", "--compiled"]),
    ("ties", &["--schema", "--compiled"]),
    ("pipeline-graph", &["--schema", "--compiled"]),
    ("impact", &["--schema", "--compiled"]),
    ("schema-change", &["--compiled"]),
    ("project-checks", &["--schema", "--compiled"]),
    ("column-docs", &["--schema", "--compiled"]),
    ("coverage", &["--schema", "--compiled"]),
    ("warehouse-lineage", &["--schema", "--compiled"]),
    ("find-expression", &["--schema", "--compiled"]),
    ("definition-conflicts", &["--schema", "--compiled"]),
    ("policy-tags", &["--schema", "--compiled"]),
    ("boundary", &["--schema", "--compiled"]),
    ("shared-logic", &["--schema", "--compiled"]),
    ("filter-pushdown", &["--schema", "--compiled"]),
    ("report-map", &["--schema", "--compiled"]),
    ("equivalence list", &[]),
    ("equivalence add", &[]),
    ("equivalence remove", &[]),
    ("equivalence suggest", &["--schema", "--compiled"]),
    ("data-profile", &["--schema"]),
    ("profile-sql", &["--schema"]),
    ("key-check", &["--schema"]),
    ("reconcile", &["--schema"]),
    ("rules-check", &["--schema"]),
    ("compare-outputs", &[]),
    ("audit-columns", &[]),
    ("workbook view", &[]),
    ("workbook find", &[]),
    ("workbook tables", &[]),
    ("workbook patch rename-field", &[]),
    ("workbook patch swap-datasource", &[]),
    ("workbook patch set-color", &[]),
    ("workbook patch set-format", &[]),
    ("notebook timeline", &[]),
    ("asset-index add", &["--schema"]),
    ("asset-index refresh", &[]),
    ("asset-index show", &[]),
    ("asset-index ask writers", &[]),
    ("asset-index ask readers", &[]),
    ("asset-index ask freshness", &[]),
    ("asset-index ask owner", &[]),
    ("asset-index ask where-defined", &[]),
    ("asset-index ask references", &[]),
    ("rename-asset", &[]),
    ("config", &["--schema", "--compiled"]),
    ("schema", &[]),
    ("schedules", &["--compiled"]),
    ("script-lineage", &["--schema"]),
    ("sqlx-config edit", &[]),
    ("sqlx-config show", &[]),
    ("asof-check", &[]),
    ("canonicalize", &["--schema", "--compiled"]),
    ("certificate", &["--schema"]),
    ("contracts-check", &[]),
    ("mine-facts", &[]),
    ("measured-savings", &["--schema", "--compiled"]),
    ("model-costs", &["--schema", "--compiled"]),
    ("report-dependencies", &[]),
    ("rewrite-rules", &[]),
    ("sample-check", &["--schema", "--compiled"]),
    ("sample-data", &["--schema", "--compiled"]),
    ("query-cost", &["--schema", "--compiled"]),
    ("snapshot-check", &["--compiled"]),
    ("table-usage", &["--schema", "--compiled"]),
    ("types", &["--schema", "--compiled"]),
    ("unused-columns", &["--schema", "--compiled"]),
    ("workload", &["--schema", "--compiled"]),
    ("contracts-withdraw", &["--schema", "--compiled"]),
    ("fd-contracts", &["--schema", "--compiled"]),
    ("semantic-coverage", &["--schema", "--compiled"]),
    ("stand-ins", &["--schema", "--compiled"]),
];

fn help(path: &[String]) -> String {
    let out = Process::new(BIN)
        .args(path)
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .expect("the kumosql binary runs");
    assert!(out.status.success(), "{path:?} --help");
    String::from_utf8(out.stdout).expect("UTF-8 help")
}

fn subcommands(help: &str) -> Vec<String> {
    help.lines()
        .skip_while(|l| l.trim_end() != "Commands:")
        .skip(1)
        .take_while(|l| l.starts_with("  "))
        .filter(|l| !l.starts_with("   "))
        .filter_map(|l| l.split_whitespace().next())
        .filter(|name| *name != "help")
        .map(str::to_string)
        .collect()
}

/// The long flags of one help text, with their visible aliases.
fn flags(help: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut add = |word: &str| {
        let name = word.trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '-'));
        if name.starts_with("--") {
            found.insert(name.to_string());
        }
    };
    for line in help.lines() {
        // an option line: `      --name <V>` or `  -n, --name <V>`
        if line.starts_with("      --") || (line.starts_with("  -") && line.contains(", --")) {
            line.split_whitespace()
                .find(|word| word.starts_with("--"))
                .into_iter()
                .for_each(&mut add);
        }
        for marker in ["[alias: ", "[aliases: "] {
            if let Some((_, rest)) = line.split_once(marker) {
                rest.split(']')
                    .next()
                    .unwrap_or_default()
                    .split(", ")
                    .for_each(&mut add);
            }
        }
    }
    found
}

/// Every runnable command of the binary and the shared options its `--help` lists.
fn binary_commands() -> BTreeMap<String, BTreeSet<&'static str>> {
    let mut out = BTreeMap::new();
    let mut level: Vec<Vec<String>> = vec![Vec::new()];
    while !level.is_empty() {
        let helps: Vec<String> = std::thread::scope(|scope| {
            let running: Vec<_> = level
                .iter()
                .map(|path| scope.spawn(|| help(path)))
                .collect();
            running.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut next = Vec::new();
        for (path, text) in level.iter().zip(&helps) {
            let subs = subcommands(text);
            if subs.is_empty() {
                let found = flags(text);
                let shared = OPTIONS
                    .iter()
                    .filter(|(_, spelled)| spelled.iter().any(|f| found.contains(*f)))
                    .map(|(option, _)| *option)
                    .collect();
                out.insert(path.join(" "), shared);
            }
            next.extend(subs.into_iter().map(|sub| {
                let mut path = path.clone();
                path.push(sub);
                path
            }));
        }
        level = next;
    }
    out
}

#[test]
fn every_command_classifies_its_shared_options() {
    let binary = binary_commands();
    let mut problems = Vec::new();
    let mut listed = BTreeSet::new();
    for row in PROVING {
        let command = row.command;
        if !listed.insert(command) {
            problems.push(format!("`{command}` is listed twice"));
        }
        let Some(takes) = binary.get(command) else {
            problems.push(format!(
                "`{command}` is listed, but there is no such command"
            ));
            continue;
        };
        for ((option, _), cell) in OPTIONS.iter().zip(&row.cells) {
            let reason = match cell {
                Absent(reason) => {
                    if takes.contains(option) {
                        problems.push(format!(
                            "`{command} {option}` exists, but is listed as absent ({reason}): \
                             stale entry"
                        ));
                    }
                    Some(*reason)
                }
                Tested(test) => {
                    // naming the function is the check: a removed test does not compile
                    let _ = test;
                    None
                }
                Shown(_) => None,
            };
            if reason.is_some_and(str::is_empty) {
                problems.push(format!("`{command} {option}` needs a reason"));
            }
            if !matches!(cell, Absent(_)) && !takes.contains(option) {
                problems.push(format!(
                    "`{command} {option}` is listed as wired, but the command does not take it"
                ));
            }
        }
    }
    for (command, inputs) in OTHERS {
        let command = *command;
        if !listed.insert(command) {
            problems.push(format!("`{command}` is listed twice"));
        }
        let Some(takes) = binary.get(command) else {
            problems.push(format!(
                "`{command}` is listed, but there is no such command"
            ));
            continue;
        };
        let inputs: BTreeSet<&str> = inputs.iter().copied().collect();
        for option in takes.difference(&inputs) {
            problems.push(if INPUTS.contains(option) {
                format!("`{command} {option}` exists, but is not listed")
            } else {
                format!("`{command} {option}` is a proof option: give the command a PROVING row")
            });
        }
        for option in inputs.difference(takes) {
            problems.push(format!(
                "`{command} {option}` is listed, but the command does not take it: stale entry"
            ));
        }
        if let Some(option) = inputs.iter().find(|o| !INPUTS.contains(o)) {
            problems.push(format!("`{command} {option}` needs a PROVING row"));
        }
    }
    for (command, takes) in &binary {
        if !listed.contains(command.as_str()) {
            problems.push(format!(
                "new command `{command}` (takes {takes:?}): add it to PROVING or OTHERS"
            ));
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

/// The projects and files the [`Case`]s read.
fn fixtures() -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-wiring-parity")
        .join(std::process::id().to_string());
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(".git")).unwrap();
    let write = |path: &str, text: &str| {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, text).unwrap();
    };
    let declare = |project: &str, table: &str| {
        write(
            &format!("{project}/definitions/{table}.sqlx"),
            &format!("config {{ type: \"declaration\", schema: \"shop\", name: \"{table}\" }}\n"),
        );
    };
    let model = |project: &str, name: &str, kind: &str, sql: &str| {
        write(
            &format!("{project}/definitions/{name}.sqlx"),
            &format!("config {{ type: \"{kind}\" }}\n{sql}\n"),
        );
    };
    write(
        "schema.sql",
        "CREATE TABLE shop.orders (customer INT64, amount INT64, order_id INT64, \
         customer_id INT64, store_id INT64);\n\
         CREATE TABLE shop.customers (customer INT64, region STRING);\n",
    );
    write("bad.json", "{");
    // two near duplicates whose columns only a schema places
    write(
        "near.sql",
        "CREATE TABLE raw.orders (order_id INT64, customer_id INT64, amount NUMERIC, qty NUMERIC);\n\
         CREATE TABLE raw.customers (id INT64, region STRING);\n",
    );
    for (name, extra) in [("a", ""), ("b", " AND region = 'eu'")] {
        let sql = format!(
            "SELECT order_id, amount, qty, region FROM raw.orders AS o JOIN raw.customers AS c \
             ON o.customer_id = c.id WHERE amount > 0{extra}"
        );
        model("near", name, "table", &sql);
    }
    write(
        "tables.json",
        r#"{"report": "SELECT amount FROM shop.orders"}"#,
    );

    let join = "FROM ${ref(\"orders\")} AS o JOIN ${ref(\"customers\")} AS c \
                ON o.customer = c.customer";
    let edited = format!("SELECT o.amount, c.region {join}");
    for (project, sql) in [
        ("joined/base", format!("SELECT amount, region {join}")),
        ("joined/head", edited.clone()),
    ] {
        declare(project, "orders");
        declare(project, "customers");
        model(project, "report", "table", &sql);
    }
    write(
        "edit.json",
        &json!({
            "schema": "kumosql/plan/v1",
            "keep": ["report"],
            "steps": [{ "op": "edit", "files": {
                "definitions/report.sqlx": format!("config {{ type: \"table\" }}\n{edited}\n"),
            }}],
        })
        .to_string(),
    );

    // `mid` is a star over `orders`: with the schema, the fold's proof names its columns
    declare("star", "orders");
    declare("star", "customers");
    model("star", "mid", "view", "SELECT * FROM ${ref(\"orders\")}");
    let sql = "SELECT amount, region FROM ${ref(\"mid\")} AS o JOIN ${ref(\"customers\")} AS c \
               ON o.customer = c.customer";
    model("star", "report", "table", sql);

    declare("cubes", "orders");
    for (name, key) in [("by_store", "store_id"), ("by_customer", "customer_id")] {
        let sql =
            format!("SELECT {key}, SUM(amount) AS net FROM ${{ref(\"orders\")}} GROUP BY {key}");
        model("cubes", name, "table", &sql);
    }

    // `report` is readable only from the compiled graph: the helper is not evaluated
    declare("helper", "orders");
    write(
        "helper/includes/cols.js",
        "function pick() { return new Date() > 0 ? 'id' : 'amount'; }\n\
         module.exports = { pick };\n",
    );
    model(
        "helper",
        "mid",
        "view",
        "SELECT id, amount FROM ${ref(\"orders\")}",
    );
    model(
        "helper",
        "report",
        "table",
        "SELECT ${cols.pick()} FROM ${ref(\"mid\")}",
    );
    let action = |name: &str, kind: &str, sql: &str, from: &str| {
        json!({
            "type": kind,
            "target": {"schema": "shop", "name": name},
            "fileName": format!("definitions/{name}.sqlx"),
            "query": sql,
            "dependencyTargets": [{"schema": "shop", "name": from}],
        })
    };
    write(
        "graph.json",
        &json!({
            "tables": [
                action("mid", "view", "SELECT id, amount FROM shop.orders", "orders"),
                action("report", "table", "SELECT id FROM shop.mid", "mid"),
            ],
            "declarations": [{
                "target": {"schema": "shop", "name": "orders"},
                "fileName": "definitions/orders.sqlx",
            }],
        })
        .to_string(),
    );
    dir
}

/// The value at `at` of the document one run prints, as JSON text.
fn value_at(dir: &Path, case: &Case, flags: &[&str]) -> Result<String, String> {
    let out = Process::new(BIN)
        .args(case.args)
        .args(flags)
        .arg("--no-config")
        .current_dir(dir)
        .env_remove("RUST_BACKTRACE")
        .stdin(Stdio::null())
        .output()
        .expect("the kumosql binary runs");
    let doc: Value = serde_json::from_slice(&out.stdout).map_err(|_| {
        format!(
            "no JSON document: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
    })?;
    Ok(doc.pointer(case.at).unwrap_or(&Value::Null).to_string())
}

fn check(dir: &Path, case: &Case) -> Result<(), String> {
    let before = value_at(dir, case, &[])?;
    let after = value_at(dir, case, case.flags)?;
    let shown =
        before.contains(case.without) && !before.contains(case.with) && after.contains(case.with);
    if shown {
        Ok(())
    } else {
        Err(format!(
            "`{}` {} is {before} without and {after} with: expected `{}`, then `{}`",
            case.flags.join(" "),
            case.at,
            case.without,
            case.with
        ))
    }
}

#[test]
fn every_shown_option_changes_its_commands_report() {
    let dir = fixtures();
    let problems: Vec<String> = std::thread::scope(|scope| {
        let running: Vec<_> = PROVING
            .iter()
            .flat_map(|row| row.cells.iter().map(move |cell| (row.command, cell)))
            .chain(
                SECOND_SPELLINGS
                    .iter()
                    .map(|(command, cell)| (*command, cell)),
            )
            .filter_map(|(command, cell)| match cell {
                Shown(case) => Some((command, case)),
                _ => None,
            })
            .map(|(command, case)| {
                let dir = &dir;
                scope.spawn(move || check(dir, case).err().map(|e| format!("{command}: {e}")))
            })
            .collect();
        running
            .into_iter()
            .filter_map(|run| run.join().unwrap())
            .collect()
    });
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    let _ = fs::remove_dir_all(&dir);
}

/// Files that declare a shared option themselves, as (file, field, how often, why it is not in
/// `shared_args.rs`). None of them is a proof option of a [`PROVING`] command except through
/// `Common`.
const DECLARED_ELSEWHERE: &[(&str, &str, usize, &str)] = &[
    (
        "main.rs",
        "schema",
        4,
        "`Common`, the global input flags (its --schema is shown by the cases here); the \
         inputs of `fix`, `lineage` and `config`",
    ),
    (
        "main.rs",
        "compiled",
        3,
        "the compiled-graph input of `lineage` (its `long` and its field) and the override of \
         `config`",
    ),
    (
        "main.rs",
        "compare_compiled",
        1,
        "the second project of `untangle`",
    ),
    (
        "asset_index_args.rs",
        "schema",
        1,
        "an input of `asset-index add`",
    ),
    (
        "parity_analysis_args.rs",
        "head_compiled",
        1,
        "the graph of the edited side of `verify`, run by SECOND_SPELLINGS",
    ),
    (
        "query_tool_args.rs",
        "schema",
        2,
        "`Tables`, beside --facts and --contracts, of `optimize`, `difference`, `prove-backend` \
         (whose --schema is shown by the cases here) and the other query tools; `certificate`, \
         which takes no facts",
    ),
    (
        "local_data_args.rs",
        "schema",
        2,
        "the tables that `profile-sql` writes queries for, and beside --results the tables whose \
         rows a warehouse returned",
    ),
    (
        "type_tool_args.rs",
        "schema",
        2,
        "`Sources` of `types` and `check`, beside --complete-schema; the partitioning that \
         `query-cost` uses",
    ),
    (
        "local_args.rs",
        "schema",
        1,
        "the columns of --project of `catalog check`",
    ),
    ("mcp_serve_args.rs", "schema", 1, "an input of `mcp serve`"),
    (
        "mcp_serve_args.rs",
        "compiled",
        1,
        "an input of `mcp serve`",
    ),
    (
        "parity_core_args.rs",
        "schema",
        2,
        "inputs of `simplify-fd` and `ties`",
    ),
    ("existing_args.rs", "schema", 1, "an input of `cube-plan`"),
    (
        "proof_project.rs",
        "compiled",
        1,
        "the graph of --project of the proof commands",
    ),
    ("dataform_args.rs", "compiled", 1, "an input of `schedules`"),
    (
        "contract_args.rs",
        "schema",
        1,
        "an input of `contracts-withdraw`",
    ),
    (
        "script_lineage_args.rs",
        "schema",
        1,
        "an input of `script-lineage`",
    ),
    (
        "local_args.rs",
        "base_compiled",
        1,
        "one side of `change-report`",
    ),
    (
        "local_args.rs",
        "head_compiled",
        1,
        "one side of `change-report`",
    ),
    (
        "parity_analysis_args.rs",
        "base_compiled",
        1,
        "`verify` takes a graph for one side only",
    ),
];

/// The shared option a line of CLI source declares, if any: a field of that name with an option
/// type, or an explicit `long` name.
fn declared(line: &str) -> Option<&'static str> {
    const FIELDS: [&str; 10] = [
        "admit",
        "same_tie_breaking",
        "congruence",
        "shared_choice",
        "schema",
        "compiled",
        "compiled_graph",
        "base_compiled",
        "head_compiled",
        "compare_compiled",
    ];
    let line = line.trim();
    let bare = line
        .strip_prefix("pub(crate) ")
        .or_else(|| line.strip_prefix("pub "))
        .unwrap_or(line);
    let field = bare.split_once(": ").and_then(|(name, kind)| {
        let an_option = ["Option<", "Vec<", "bool,", "String,", "PathBuf,"]
            .iter()
            .any(|start| kind.starts_with(start));
        FIELDS.into_iter().find(|field| *field == name && an_option)
    });
    // `compiled_graph` is how some commands name their --compiled
    let field = field.map(|f| if f == "compiled_graph" { "compiled" } else { f });
    field.or_else(|| {
        OPTIONS
            .iter()
            .flat_map(|(_, spelled)| spelled.iter())
            .filter(|flag| {
                let name = &flag[2..];
                line.contains(&format!("long = \"{name}\""))
                    || line.contains(&format!(".long(\"{name}\")"))
            })
            .find_map(|flag| {
                FIELDS
                    .into_iter()
                    .find(|f| f.replace('_', "-") == flag[2..])
            })
    })
}

/// The lines of `text` outside function signatures: a parameter is not a flag.
fn outside_signatures(text: &str) -> impl Iterator<Item = &str> {
    let mut open = 0;
    text.lines().filter(move |line| {
        let code = line.trim_start();
        let starts = ["fn ", "pub fn ", "pub(crate) fn "]
            .iter()
            .any(|start| code.starts_with(start));
        if open == 0 && !starts {
            return true;
        }
        open += line.matches('(').count() as i64 - line.matches(')').count() as i64;
        false
    })
}

#[test]
fn shared_options_are_declared_in_shared_args() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found: BTreeMap<(String, &str), usize> = BTreeMap::new();
    let mut folders = vec![source.clone()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            let name = path.strip_prefix(&source).unwrap().display().to_string();
            if name == "shared_args.rs" {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap();
            for line in outside_signatures(&text) {
                if let Some(option) = declared(line) {
                    *found.entry((name.clone(), option)).or_default() += 1;
                }
            }
        }
    }
    let allowed: BTreeMap<(String, &str), usize> = DECLARED_ELSEWHERE
        .iter()
        .map(|(file, field, times, why)| {
            assert!(!why.is_empty(), "{file} {field} needs a reason");
            ((file.to_string(), *field), *times)
        })
        .collect();
    assert_eq!(
        found, allowed,
        "shared options declared outside shared_args.rs differ from DECLARED_ELSEWHERE: declare \
         a new one in shared_args.rs, or list it with its reason; remove a stale entry"
    );
}
