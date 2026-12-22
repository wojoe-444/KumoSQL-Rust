# Project refactoring

## Get advice from SQL or SQLX text

Both advisors run locally on strings. They need no project registration, workspace, settings file, or temporary directory. They never run the SQL.

```rust
use kumosql::refactor::{advisor, incremental_fit};
use serde_json::json;

let sql = "SELECT id, updated_at FROM events";
let fit = incremental_fit::advise_query(sql);
assert_eq!(fit[0].edges[0].watermark.as_deref(), Some("updated_at"));

let jobs = [json!({"referenced_tables": ["recent"], "total_bytes_billed": 25000000})];
let advice = advisor::advise_sql([("recent", sql)], &jobs).unwrap();
assert_eq!(advice.candidates[0]["id"], "store:recent");
```

For incremental fit, `advise_queries` treats each named SQL query as a full refresh. Use `advise_script` or `advise_sql` when supplying a schema or cost assumptions. A suggested pattern still needs verification after conversion.

For materialization advice, `advise_sql` treats named queries as views. Use `advisor::advise_script(sql, &jobs)` for a bare query named `query` or a script with explicit `CREATE VIEW` and `CREATE TABLE ... AS SELECT` definitions. Use the exact model name in `referenced_tables` for reads or `destination_table` for builds. Jobs without billed bytes are excluded. Empty history produces no candidates. An undeclared external input makes freshness conditional.

Both modules accept a single action with `advise_sqlx` or a collection of `(name, sqlx)` pairs with `advise_sqlx_models`. Supply a model name without a file extension. A literal config name takes precedence. The static loader resolves references between actions in memory.

```rust
use kumosql::refactor::incremental_fit;

let actions = [
    ("events", r#"config { type: "view" }
        SELECT id, updated_at FROM raw.events"#),
    ("recent", r#"config { type: "table" }
        SELECT id, updated_at FROM ${ref("events")}"#),
];
let fit = incremental_fit::advise_sqlx_models(actions).unwrap();
assert_eq!(fit[0].model, "recent");
```

Use `advise_sqlx_with_options` in either module to pass the same pairs with custom options. The materialization advisor also takes job records as its second argument.

## Verify and reduce models

Use `kumosql::refactor::pipeline_equivalence::prove_pair` to compare two models in a loaded pipeline. The `consolidate`, `shared_models`, and `table_minimizer` modules expose other specific refactor proposals and their proofs.

Use `kumosql::refactor::project_reduction::reduce_project` with `ReduceOptions` to search for a smaller project that preserves the selected outputs. Inspect the proposed edits and proof evidence before applying changes. A timeout or unknown result leaves the proposed change unproven. Set `ReduceOptions::work_budget` to bound the search by prover work instead of time (equal inputs and budget give the same patch) and `ReduceOptions::proof_cache` to reuse proofs across runs; see [proof records](proof-records.md). A move is proved model by model and composed, so a long chain is not inlined into the kept output: each kept output records `proof` (`direct` or `composed`, with its `chain` of local proofs) in `ProjectReduction::proofs` and `checks`. `ReduceOptions::max_attempts` bounds the search by prover checks, and `ReduceOptions::resume` names a state file the search continues from and writes (a local file with the SQL reached; nothing is written without it): an interrupted run resumed with the same total `max_attempts` equals one uninterrupted run. See [the CLI guide](cli.md#reduce-composed-proofs-and-resuming).

Set `ReduceOptions::ranking` (`table_minimizer::RankingConfig`) to weight the axes of a move (`weights`: `complexity`, `duplication`, `depth`), refuse a move that improves one axis while worsening another by more than `max_worsening` unless `allow_worsening`, and price scan bytes (`cost`, a `kumosql_analysis::cost::CostContext`). `ProjectReduction::move_ranking` (JSON `move_ranking`) holds each move with its axis changes, flags, rank, score and score inputs, the refused moves, and the totals; the score is `benefit / (1 + risk)` as in [the CLI guide](cli.md#reduce-axes-ranking-and-refusal). It orders and reports the moves the search proved and, as an extra filter, can leave one out; it never changes what a proof means.

A file whose header marks it as generated from a spec (see [generated files](config.md#generated-files)) is left as written by `reduce_project` and refused by `consolidate_tables`: the next generation run would overwrite the edit. Set `ReduceOptions::include_generated` or `ConsolidateOptions::include_generated` (CLI `--include-generated`, Python `include_generated=True`) to allow it. `ReduceOptions::generated_marker` overrides the default marker. The reduction lists each generated file in `ProjectReduction::generated` and names its spec in the `removed` and `fixed` entries.

`consolidate_tables` refuses a fold when a model outside the fold still reads a table being folded away (`ConsolidationErrorKind::StillReadOutside`, code `still_read_outside`). The message names each such table with the models that read it (`proj.ds.items is still read by proj.ds.report_a, proj.ds.report_b`), at most 20 readers per table followed by `(and N more)`, so you can add them to the fold or rewrite them first. The CLI returns it as an input error (exit 2) with the same text.

A standalone assertion (`type: "assertion"`) is not such a reader, as in `reduce`: it checks a folded table rather than building on it, so it never blocks the fold. `ConsolidationResult::follow_up` (`FoldFollowUp`) reports what the fold does to the assertions on the folded tables, and the output adds each list only when it is not empty:

- `assertion_readers`: each standalone assertion that reads a folded table, with the folded tables it `reads`. Without `ConsolidateOptions::migrate_assertions` it is `dropped` (it would read a table that is gone); with it, it is rewritten to read what the folded tables read, those tables inlined as WITH tables, and `migrated` with that `sql` once proved to return the rows it returned.
- `dropped_assertions`: each check of a folded table's inline `assertions` (`uniqueKey`, `nonNull`, `rowConditions`) that goes with it, with why. Without `migrate_assertions` that is every check (the `notes` line is kept as before).
- `migrated_assertions` (`migrate_assertions`, CLI `--migrate-assertions`, Python `migrate_assertions=True`): each check settled as `reduce --migrate-assertions` settles it, in the same shape: `subsumed` when the target is proved to return the folded table's rows on the columns the check reads and its config already states the check, `migrated` to the target's config when the same proof holds, else `migrated` to a standalone assertion over the folded table's own query (the folded tables it reads inlined), proved to return those rows. A check none of these settles is listed in `dropped_assertions`.
- `assertion_files`: the standalone assertion files proposed for those checks (`{model, path, migrated_from, text}`, beside the folded table's file). `consolidate` is a preview, so nothing is written; the proposed query names tables by key.

The proofs behind these moves are made against the project as it stands and hold together with the fold's own proof: apply them only with a fold whose `status` is `equivalent`.

`ConsolidateOptions::usage` (CLI `--usage FILE`, repeatable, and the `usage` key of `kumosql.yaml`; Python `usage=[...]`) takes usage exports as `reduce --usage` reads them. A folded table an export names is read by something outside the project, so the fold is refused (`ConsolidationErrorKind::ExternallyConsumed`, code `externally_consumed`; the message names each table and the file names of the exports, never their paths) unless `ConsolidateOptions::allow_delete` (`--allow-delete TABLE`, Python `allow_delete=[...]`) names it; the output then lists it in `externally_consumed` with its `usage_exports`. The exports are read from local files; nothing is contacted.

`ConsolidateOptions::admit_execution` (CLI and Python `admit="execution"`, combined with `universal` and `data` as comma-separated categories) admits a fold whose proof rests on an execution assumption, exactly as `reduce` and `minimize` admit one: stable-per-query calls (`CURRENT_DATE()`, `CURRENT_TIMESTAMP()`, `SESSION_USER()`, ...) evaluated once per query, or float aggregation order. The premise is listed in `assumptions` and as an `authorized_premise` reason of `admission`. A per-row volatile call (`RAND()`, `GENERATE_UUID()`) is never admitted. `ProveModelsOptions::admit_execution` gives `prove_models` the same admission.

Set `ReduceOptions::keep_policy` (`project_reduction::keep_set::KeepPolicy`) to protect and preview. `usage` lists the tables usage exports name (`UsageRef { table, source }`), `protect_schemas` and `protect_names` hold globs, `allow_delete` names actions that may go anyway, `keep_file` carries a saved `KeepSet`, and `preview` plans without proving. Put `"auto"` in the keep list to also keep every action that only assertions read, or nothing reads. Every root (a usage-export table, a protected match, an `auto` pick) stays in the project as written: it is never deleted, rewritten away or folded. `ProjectReduction::to_json` adds `keep_set` (`{explicit, auto_roots: {no_readers, usage_exports, protected}}`, readable back with `KeepSet::from_json`), `keep_refusals`, `deletion_groups` (every deletion and fold by reason, with its evidence) and `preview`. See [the CLI guide](cli.md#reduce-the-keep-set-and-the-preview).

`ReduceOptions::assertions` (`project_reduction::AssertionMode`) sets how assertions are treated. The default, `Guarding`, keeps every assertion that checks a table a kept action reads (and what it reads), and drops only an assertion that checks nothing a kept action reads; `Strict` drops none. `ProjectReduction::retained_assertions` lists each kept assertion with the dependency that keeps it, `dropped_assertions` gives each drop a `code` and reason, and `fact_dependencies` names the assertion or declaration that supplies each declared key or NOT NULL column and the kept outputs whose proofs may rest on it. A declared fact whose running assertions are all dropped or disabled is removed before the search, so no move rests on it. See [the CLI guide](cli.md#reduce-assertions).

`ReduceOptions::assume_assertions` lets a move rest on a declared key or NOT NULL column that an enabled, retained assertion states, assumed to pass: every other declared fact is removed first, the proof is reported as `conditional`, and each fact relied on is listed with its assertion (`admitted_as: "assumed_passing_assertion"`). `withheld_facts` removes facts a contract records as violated, and `fact_check_sql` attaches the read-only check of each fact. The library default stays strict; the `kumosql_api` commands default to assuming (`kumosql_api::RefactorAdmission`). `kumosql_refactor::assumed_facts` does the same narrowing for any prover schema (`consolidate`, `model-reuse`). See [refactor admission](cli.md#refactor-admission-assertions-assumed-to-pass).

Set `ReduceOptions::compiled_graph` to a parsed `dataform compile --json` value to take dependencies and declarations from the compiled graph. The edits still apply to the original `.sqlx` text, so `${...}` expressions and `js` blocks keep their bytes. `ProjectReduction::resolution` counts actions taken from the graph and from raw SQLX.

### Congruence

Pass `--congruence` (and `--shared-choice`) to `minimize`, `reduce`, `verify`, `apply-plan` or `plan-refactor`, or set `ProveModelsOptions::congruence`, `MinimizeOptions::congruence` or `ReduceOptions::congruence`, to try [congruence](prove-and-checks.md#prove-an-edit-by-congruence) when the layer and inlined proofs fail: the changed CTEs, derived tables or branches are proven one by one and everything outside them must be identical. An unchanged tie-dependent clause no longer blocks the model, but a proof that rests on it needs `shared_choice` and is never admitted automatically. The method is `congruence` and `lemmas` lists each changed subtree.

## Refactor inline SQL and SQLX

Pass named snippets directly. These calls run locally in memory and require no workspace, settings file, source catalog, or project directory.

For plain SQL, use `shared_models::repeated_ctes_sql` and `extract_shared_cte_sql` to get rewritten queries. Use `project_reduction::reduce_queries` with `None` for the optional schema to get a patch with `<name>.sql` paths.

For SQLX, the following example finds a common CTE and separately reduces the original inputs to one requested output.

```rust
use kumosql::refactor::project_reduction::{reduce_sqlx, ReduceOptions};
use kumosql::refactor::shared_models::{
    extract_shared_model_sqlx, repeated_ctes_sqlx, ExtractOptions,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let models = [
        ("orders", "SELECT 1 AS id, 2 AS amount"),
        ("ids", r#"config { type: "view" }
            WITH paid AS (SELECT id, amount FROM ${ref("orders")} WHERE amount > 0)
            SELECT id FROM paid"#),
        ("amounts", r#"WITH paid AS (SELECT id, amount FROM ${ref("orders")} WHERE amount > 0)
            SELECT amount FROM paid"#),
    ];
    let options = ExtractOptions { min_nodes: Some(3), ..Default::default() };
    for group in repeated_ctes_sqlx(models, 3)? {
        if group.extractable() {
            let patch = extract_shared_model_sqlx(models, &group.id, &options)?;
            println!("{} {}", patch.new_file, patch.verdict());
        }
    }
    let reduction = reduce_sqlx(models, &["ids"], &ReduceOptions::default())?;
    println!("{} {}", reduction.verdict(), reduction.actions_after);
    Ok(())
}
```

Each SQLX pair supplies a unique file stem and the original source text. Patch paths are virtual `definitions/<name>.sqlx` paths. A SQLX config can override the target name used by `ref()` and the list of outputs to keep. Use the same minimum node count for discovery and extraction. Without a default dataset, a generated name such as `paid_shared` avoids colliding with the local `paid` CTE. Inspect the patch's `files`, `checks`, and `diagnostics` before using the edits.

To compare complexity, `project_reduction::project_score_sql` accepts SQL strings and `project_score_sqlx` accepts named SQLX pairs. The SQLX score counts rendered queries and excludes declarations. Only an explicit call to `ProjectReduction::apply` writes changes to disk.

### Long paths on Windows

Project folders nested below long directory names can pass Windows' 260-character limit. Reading a project and `ProjectReduction::apply` (read, write, delete, folder creation), shared-model extraction, `--write` and `--out` file options, and the caches use the extended-length path form (`\\?\`) on Windows; other platforms are unaffected. `kumosql_core::fs_paths` holds the wrappers (`read_to_string`, `write`, `create_dir_all`, `remove_file`, `rename`, `read_dir`, ...) and `display_path`, which removes the `\\?\` and `\\?\UNC\` prefixes. Error messages show the path as the caller gave it, never the `\\?\` form. The same files are touched as before; only the spelling of the path handed to the operating system changes. Windows CI covers a project whose deepest file is over 260 characters.

## Proof routes, tiers and unlockers

`consolidate` and `shared-models` say how each candidate was proved and, when it was not, what stands in the way. Everything here is computed locally from the project; nothing is contacted.

**Tier.** Every candidate sits in one tier (`kumosql_refactor::proof_tiers::Tier`):

| Tier | Meaning |
| --- | --- |
| `proved` | proved and admitted by the policy |
| `conditional` | a proof exists under assumptions, or was found and refused by the policy, or an input is missing; `unlockers` say what would settle it |
| `unknown` | not proved, and nothing known would unlock it |
| `refuted` | a checked difference |

A `consolidate` result keeps its `status` (`equivalent` or `unknown`) and adds `tier`. A fold the prover proved but the admission policy refused has `status: "unknown"` and `tier: "conditional"`, with no `unknown_reason`, because a proof exists. A conditional candidate is never applied or patched unless the existing admission option (`ConsolidateOptions::admission`, `ExtractOptions::admission`) admits it: the tier only explains what is missing.

**Proof route.** `proved_by` names the cheapest route that proved the candidate. A candidate is as costly as its costliest check.

- `congruence`: the folded query and the original are the same normalized query once aliases are renamed and the folded tables are inlined. It is tried only when nothing is assumed: the canonical form carries no assumption, neither query is nondeterministic or ordered by a limit, there are no pipe operators, and neither query can fail at run time (so arithmetic that can overflow goes to the prover). In case of doubt the prover decides.
- `by_construction`: an extraction whose rewritten models read the new shared model in place of a textually identical WITH table. Each rewritten read must be a plain identity read of the shared query, the rest of the consumer must be unchanged, and the shared query must be deterministic.
- `prover`: the pipeline prover.

Both fast routes run only with the default prover. A caller-supplied `prove` function is never short-circuited.

**Unknown reason.** An unproved candidate carries `unknown_reason`, in the prover's own vocabulary (`missing_rule`, `masked_template`, `missing_schema`, `nondeterministic`, `timeout`, ... with a `location` and a `resolution`). It is omitted when a proof was found, even a refused one.

**Unlockers.** A conditional candidate lists `unlockers`, cheapest first. All of them are needed:

- `{"kind": "assumption", "assumption": ..., "check_sql": ...}`: the candidate holds if this holds in the data. `check_sql` is generated by KumoSQL and counts the rows that break the assumption (zero when it holds). It is empty when no check can be generated. It never contains project data.
- `{"kind": "flag", "flag": ...}`: a flag or library option that would admit the candidate. `--stable-selection` is a CLI flag of `consolidate`. `admission.authorized_facts` and `admission.accept_error_scope` are library options (`AdmissionPolicy`); `consolidate` sets them from `--data authorize` (or `--admit data`) and `--admit universal`, as `minimize`, `reduce`, `verify`, `apply-plan` and `shared-models` do from `--admit data` and `--admit universal`, and by default authorizes the declared facts an enabled assertion states (see [refactor admission](cli.md#refactor-admission-assertions-assumed-to-pass)).
- `{"kind": "missing_input", "input": "schema" | "facts" | "contracts" | "compiled"}`: an input to supply.

**Rank.** `shared-models --tiers` (Rust `candidate_tiers`, Python `tiers=True`) proves up to 25 extractable groups and lists groups proved first, then conditional, then unknown, then refuted. A group that cannot be extracted is placed from its diagnostic (a Dataform expression the loader cannot resolve is `conditional` on a compiled graph). Conditional groups get a 1-based `rank`: fewest unlockers first, then the lowest total cost (a flag costs 1, a schema or compiled graph 2, facts or contracts 3, an assumption with a check 4, one without 5), then the group id. The same project always gives the same order. The output gets a `tiers` count of `proved`, `conditional`, `unknown`, `refuted` and `unchecked` (groups beyond the limit, whose patch was not checked).

## Shared models: conventions, reuse and materialization

When the project was loaded from a compiled graph (`kumosql shared-models --compiled FILE`, or a `Pipeline` whose `compiled_keys` name the edited models), each edited model is proved on the SQL the graph holds: the checker builds the patched queries in memory from `Model::sql` and compares them with the queries before the patch. It never reloads the patched `.sqlx` text for such a model, where `${...}` expressions the loader cannot resolve would stay masked and leave the proof `unknown`. The patch (`diff`, `files`) still edits the original files as written.

`kumosql shared-models PROJECT_DIR --group-id ID` (and `shared_models::extract_shared_model`) builds a reviewable patch that moves a repeated CTE into a new model. Beyond the proved rewrite, the patch carries four more things. Everything is local and read-only: nothing is written and nothing is contacted.

**Name.** A CTE name that says something (`paid`) is kept. A generic one (`base`, `data`, `src`, `misses`, ...) gets a descriptive name from the table the query reads and its role: `orders_filtered`, `orders_aggregated`, `orders_joined`. The convention file's `name_prefix` is added. A taken name gets the existing `_shared` suffix. `name_proposal` shows the basis, the role and whether a suffix was needed.

**Config.** The new file's `config` block is filled from the consumers and the project, and `inferred_config` lists the evidence for each part:

- `schema`: the schema the convention file requires for the name's prefix, else the schema most consumers write. It is only written when a consumer writes its schema explicitly, or the project writes two-part refs, or the convention file requires one.
- two-part `ref("schema", "name")`: when any consumer writes one, the patch does too.
- `tags`: the tags every consumer carries, plus the convention file's `required_tags`.
- `description`: written when a consumer has one or the convention file requires one, in the style of the consumers' (a closing full stop when most of theirs have one).
- `assertions.uniqueKey`: only when the grain is derived from the query (for example a `GROUP BY`), never from a declared or assumed key.
- `assertions.nonNull`: output columns that are plain columns of the one table the query reads and that its `WHERE` rejects NULL for (`IS NOT NULL`, or a comparison with a constant).

With none of this, the config is the bare `config { type: "view" }`.

### Convention file

A small YAML file, named by `--conventions FILE` or the `conventions` key of [`kumosql.yaml`](config.md). Every key is optional and an unknown key is an input error:

```yaml
name_prefix: int_
naming_pattern: "^int_[a-z0-9_]+$"   # a regular expression every new name must match
required_tags: [shared]
require_description: true
schemas: { int_: analytics_int }     # name prefix -> the schema such a model lives in
partition_by: sold_on                # cube-plan --emit-sqlx: partition cubes on this grain column
cluster_by: [channel, store_id]      # cube-plan --emit-sqlx: cluster cubes on these, in order (at most 4)
```

`partition_by` and `cluster_by` (a column, or `table.column`) are read by [`cube-plan --emit-sqlx`](cube-plan.md#writing-the-plan-as-sqlx) only: a generated cube is partitioned and clustered on them when its grain has the columns.

The loaded patch is linted: the convention rules are checked on the new model, and the project's own checks ([`project-checks`](cli.md)) are run before and after; `lint.new_findings` lists those the patch introduces. `lint.passed` is true only when both lists are empty. A name given with `--name` is never changed, so a name that breaks `naming_pattern` is reported, not corrected. The file is read once (up to 256 KiB), never written, and an error names the file but never repeats its text.

### Reuse of an existing model

Before proposing a new model, the existing models are searched for one that already holds the query: first the exact duplicates of the duplicate detector (`matched_by: "fingerprint"`), then models that expose the CTE's columns (`matched_by: "prover"`), up to 8 candidates. Models that read a consumer (a cycle), disabled models, incremental tables, and models with pre/post operations or computed expressions are never candidates. For a candidate the prover must show it returns the CTE's rows, and then every consumer, rewritten to read the existing model, is proved against its original with the default admission policy. Only when every one is `proven` and admitted is `reuse.proposed` true, and `reuse.files` and `reuse.diff` hold the rewrite. An unproven consumer, or a candidate whose rows differ, gives `proposed: false` with the reason, and no files. The extraction patch is still offered. Reuse is searched in project folders and SQLX inputs; plain `(name, sql)` extraction has no files to rewrite and does not search.

### View or table

`materialization` gives `recommended`, the `reasons` and the `evidence` (readers, the work the query does, node count, and the cadences of the readers read from tags such as `daily` and `hourly`, or the production schedules of `--workflows`, `ExtractOptions::schedules` in Rust). A table is recommended when the query does heavy work (aggregation, a join, a window, DISTINCT, a set operation, or at least 40 AST nodes), at least two models read it, and the readers do not refresh at different cadences. Otherwise a view. When `--kind` is not given the patch uses the recommendation; an explicit kind is kept and `matches_choice` shows the disagreement. No table sizes or query costs are read, so `scan_cost` is null; use the advisor for a costed answer.

### Near-duplicate supersets

SELECTs that drifted apart (an extra column, an extra filter, a different constant) are not repeats, so the patch above does not take them. `shared_models::near_duplicate_supersets` (CLI `shared-models --near-duplicates`, Python `near_duplicates=True`; `near_duplicate_supersets_sql` for `(name, sql)` pairs) proposes one shared superset model per absorbable cluster of `duplicates`: the common FROM clause and filters, the union of the columns plus the columns each variant's own filters read, and, when every variant has its own filter, their disjunction. Every variant becomes a thin caller, and each caller is proved equal to its variant with the superset inlined, under `NearSupersetOptions::admission` (and `admit_execution` for `CURRENT_DATE`-style calls). Only proven groups carry SQL. The plan (`shared_models::near_dup::plan_with`, re-exported as `SupersetPlan`, `PlanRefusal` and `Widen`) refuses DISTINCT, windows, QUALIFY, ORDER BY / LIMIT and grouped variants whose filters differ, since filtering their superset afterwards would change rows.

The table minimizer uses the same plan for its `factor superset` moves (with `MinimizeOptions::factor`), and merges a table onto a proven superset table with `subsume` moves; see [superset merges](cli.md#reduce-and-minimize-superset-merges-and-near-duplicate-factoring).
