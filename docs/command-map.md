# Command map

Every analysis `kumosql` can run, the library code behind it, and the schema of its document.
Embedders call the same code the command calls: use the `kumosql_api` function, or the library
module under it for typed access.

`kumosql capabilities` prints this table as JSON (`kumosql/capabilities/v1`), generated from the
same registry in `crates/kumosql-api/src/capabilities.rs`, so a script can ask a binary which
commands, schemas, input formats and optional features it has instead of parsing `--help`.
`kumosql schema capabilities` prints the schema. The document is stable across patch releases:
a patch release never removes or renames a command, an input format id or a field, and only
`kumosql_version` differs between two builds with the same features. New commands arrive in minor
releases and add rows to `commands`.

`kumosql lsp` (feature `lsp`), `kumosql mcp serve` and `kumosql schema` print no report and are
listed under `other_commands`. The `features` list names the optional Cargo features compiled into the binary
(`lsp`); the Python package is built without optional features.

## Commands

Rows are checked against the registry by `crates/kumosql-cli/tests/integration/command_map.rs`:
add a command, and the test fails until its row is here and its schema file exists. The `kumosql
schema` name is the first column.

| Command | Invocation | API function | Library module | Schema |
| --- | --- | --- | --- | --- |
| `actions` | `kumosql actions` | `kumosql_api::actions` | `kumosql_pipeline::actions` | `kumosql/actions/v1` |
| `malloy` | `kumosql malloy` | `kumosql_api::malloy` | `kumosql_pipeline::malloy_model` | `kumosql/malloy/v1` |
| `malloy-resolve` | `kumosql malloy resolve` | `kumosql_api::malloy_resolve` | `kumosql_pipeline::malloy_model` | `kumosql/malloy-resolve/v1` |
| `check-malloy` | `kumosql check-malloy` | `kumosql_api::check_malloy` | `kumosql_pipeline::malloy_check` | `kumosql/check-malloy/v1` |
| `transforms` | `kumosql transforms` | `kumosql_api::transforms` | `kumosql_pipeline::transforms` | `kumosql/transforms/v1` |
| `untangle` | `kumosql untangle` | `kumosql_api::untangle` | `kumosql_analysis::untangle` | `kumosql/untangle/v1` |
| `serve` | `kumosql serve` | `kumosql_api::serve` | `kumosql_analysis::malloy_serving` | `kumosql/serve/v1` |
| `containment` | `kumosql containment` | `kumosql_api::containment` | `kumosql_analysis::value_containment` | `kumosql/containment/v1` |
| `to-sqlx` | `kumosql to-sqlx` | `kumosql_api::to_sqlx` | `kumosql_pipeline::to_sqlx` | `kumosql/to-sqlx/v1` |
| `fix` | `kumosql fix` | `kumosql_api::fix_sql` | `kumosql_rewrite` | `kumosql/fix/v1` |
| `format` | `kumosql format` | `kumosql_api::format_sql` | `kumosql_sql::formatting` | `kumosql/format/v1` |
| `rewrite` | `kumosql rewrite` | `kumosql_api::rewrite_with` | `kumosql_rewrite` | `kumosql/rewrite/v1` |
| `prove` | `kumosql prove` | `kumosql_api::prove_with_contracts` | `kumosql_prover` | `kumosql/prove/v1` |
| `check` | `kumosql check` | `kumosql_api::check_query` | `kumosql_types` | `kumosql/check/v1` |
| `lineage` | `kumosql lineage` | `kumosql_api::lineage` | `kumosql_pipeline::lineage` | `kumosql/lineage/v1` |
| `query-containment` | `kumosql query-containment` | `kumosql_api::query_containment` | `kumosql_prover` | `kumosql/query-containment/v1` |
| `assets` | `kumosql assets` | `kumosql_api::scan_assets` | `kumosql_assets::asset_index` | `kumosql/assets/v1` |
| `change-report` | `kumosql change-report` | `kumosql_api::change_report` | `kumosql_refactor::change_report` | `kumosql/change-report/v1` |
| `mcp-tools` | `kumosql mcp tools` | `kumosql_api::mcp_tools` | `kumosql_mcp::tools` | `kumosql/mcp-tools/v1` |
| `mcp-call` | `kumosql mcp call` | `kumosql_api::mcp_call` | `kumosql_mcp::tools` | `kumosql/mcp-call/v1` |
| `facts` | `kumosql facts` | `kumosql_api::facts` | `kumosql_analysis::assertion_facts` | `kumosql/facts/v1` |
| `checks` | `kumosql checks` | `kumosql_api::checks` | `kumosql_checks` | `kumosql/checks/v1` |
| `business-checks` | `kumosql business-checks` | `kumosql_api::business_checks` | `kumosql_checks` | `kumosql/business-checks/v1` |
| `cube-plan` | `kumosql cube-plan` | `kumosql_api::cube_plan_with_contracts` | `kumosql_analysis::cube_plan` | `kumosql/cube-plan/v1` |
| `semantic-parity` | `kumosql semantic-parity` | `kumosql_api::semantic_parity` | `kumosql_analysis::semantic_parity` | `kumosql/semantic-parity/v1` |
| `sql-complexity` | `kumosql sql-complexity` | `kumosql_api::sql_complexity` | `kumosql_sql::formatting` | `kumosql/sql-complexity/v1` |
| `sql-validate` | `kumosql sql-validate` | `kumosql_api::sql_validate` | `kumosql_sql::validation` | `kumosql/sql-validate/v1` |
| `sql-script` | `kumosql sql-script` | `kumosql_api::sql_script` | `kumosql_sql::scripts` | `kumosql/sql-script/v1` |
| `translate-duckdb` | `kumosql translate-duckdb` | `kumosql_api::translate_duckdb` | `kumosql_duckdb::translate` | `kumosql/translate-duckdb/v1` |
| `eval` | `kumosql eval` | `kumosql_api::eval_sql` | `kumosql_eval` | `kumosql/eval/v1` |
| `facts-propagate` | `kumosql facts-propagate` | `kumosql_api::facts_propagate` | `kumosql_pipeline::fact_propagation` | `kumosql/facts-propagate/v1` |
| `contracts-admit` | `kumosql contracts-admit` | `kumosql_api::contracts_admit` | `kumosql_contracts` | `kumosql/contracts-admit/v1` |
| `simplify-fd` | `kumosql simplify-fd` | `kumosql_api::simplify_fd` | `kumosql_prover::fd_rewrite` | `kumosql/simplify-fd/v1` |
| `ties` | `kumosql ties` | `kumosql_api::ties` | `kumosql_prover::tie_determinism` | `kumosql/ties/v1` |
| `pipeline-graph` | `kumosql pipeline-graph` | `kumosql_api::pipeline_graph` | `kumosql_pipeline::graph` | `kumosql/pipeline-graph/v1` |
| `impact` | `kumosql impact` | `kumosql_api::impact` | `kumosql_pipeline::impact` | `kumosql/impact/v1` |
| `schema-change` | `kumosql schema-change` | `kumosql_api::schema_change` | `kumosql_pipeline::schema_change` | `kumosql/schema-change/v1` |
| `project-checks` | `kumosql project-checks` | `kumosql_api::project_checks` | `kumosql_pipeline::project_checks` | `kumosql/project-checks/v1` |
| `column-docs` | `kumosql column-docs` | `kumosql_api::column_docs` | `kumosql_pipeline::column_docs` | `kumosql/column-docs/v1` |
| `coverage` | `kumosql coverage` | `kumosql_api::coverage` | `kumosql_pipeline::coverage` | `kumosql/coverage/v1` |
| `warehouse-lineage` | `kumosql warehouse-lineage` | `kumosql_api::warehouse_lineage` | `kumosql_pipeline::lineage_table` | `kumosql/warehouse-lineage/v1` |
| `table-profile` | `kumosql table-profile` | `kumosql_api::table_profile` | `kumosql_pipeline::table_profile` | `kumosql/table-profile/v1` |
| `duplicates` | `kumosql duplicates` | `kumosql_api::duplicates` | `kumosql_analysis::duplicates` | `kumosql/duplicates/v1` |
| `overlap` | `kumosql overlap` | `kumosql_api::overlap` | `kumosql_analysis::overlap` | `kumosql/overlap/v1` |
| `rollups` | `kumosql rollups` | `kumosql_api::rollups` | `kumosql_analysis::rollups` | `kumosql/rollups/v1` |
| `model-reuse` | `kumosql model-reuse` | `kumosql_api::model_reuse` | `kumosql_analysis::model_reuse` | `kumosql/model-reuse/v1` |
| `view-candidates` | `kumosql view-candidates` | `kumosql_api::view_candidates` | `kumosql_analysis::view_candidates` | `kumosql/view-candidates/v1` |
| `reconcile-sql` | `kumosql reconcile-sql` | `kumosql_api::reconcile_sql` | `kumosql_analysis::reconcile` | `kumosql/reconcile-sql/v1` |
| `fingerprint-sql` | `kumosql fingerprint-sql` | `kumosql_api::fingerprint_sql` | `kumosql_analysis::fingerprint` | `kumosql/fingerprint-sql/v1` |
| `key-check-sql` | `kumosql key-check-sql` | `kumosql_api::key_check_sql` | `kumosql_analysis::key_check` | `kumosql/key-check-sql/v1` |
| `infer-schema` | `kumosql infer-schema` | `kumosql_api::infer_schema` | `kumosql_pipeline::schema_infer` | `kumosql/infer-schema/v1` |
| `join-order` | `kumosql join-order` | `kumosql_api::join_order` | `kumosql_analysis::joinorder` | `kumosql/join-order/v1` |
| `incremental` | `kumosql incremental` | `kumosql_api::incremental` | `kumosql_analysis::incremental` | `kumosql/incremental/v1` |
| `ci-check` | `kumosql ci-check` | `kumosql_api::ci_check_report` | `kumosql_refactor::ci_check` | `kumosql/ci-check/v1` |
| `consolidate` | `kumosql consolidate` | `kumosql_api::consolidate` | `kumosql_refactor::consolidate` | `kumosql/consolidate/v1` |
| `prove-models` | `kumosql prove-models` | `kumosql_api::prove_models` | `kumosql_refactor::pipeline_equivalence` | `kumosql/prove-models/v1` |
| `shared-models` | `kumosql shared-models` | `kumosql_api::shared_models` | `kumosql_refactor::shared_models` | `kumosql/shared-models/v1` |
| `minimize` | `kumosql minimize` | `kumosql_api::minimize` | `kumosql_refactor::table_minimizer` | `kumosql/minimize/v1` |
| `reduce` | `kumosql reduce` | `kumosql_api::reduce` | `kumosql_refactor::project_reduction` | `kumosql/reduce/v1` |
| `advisor` | `kumosql advisor` | `kumosql_api::advisor` | `kumosql_refactor::advisor` | `kumosql/advisor/v1` |
| `metric-definition` | `kumosql metric-definition` | `kumosql_api::metric_definition` | `kumosql_analysis::metrics` | `kumosql/metric-definition/v1` |
| `metric-candidates` | `kumosql metric-candidates` | `kumosql_api::metric_candidates` | `kumosql_analysis::metrics` | `kumosql/metric-candidates/v1` |
| `metric-proof` | `kumosql metric-proof` | `kumosql_api::metric_proof` | `kumosql_refactor::metric_proof` | `kumosql/metric-proof/v1` |
| `metric-consistency` | `kumosql metrics consistency` | `kumosql_api::metric_consistency` | `kumosql_analysis::metrics` | `kumosql/metric-consistency/v1` |
| `metric-acknowledge` | `kumosql metrics acknowledge` | `kumosql_api::metric_acknowledge` | `kumosql_analysis::metrics` | `kumosql/metric-acknowledge/v1` |
| `baseline-write` | `kumosql baseline write` | `kumosql_api::baseline_write` | `kumosql_analysis::baseline` | `kumosql/baseline-write/v1` |
| `baseline-update` | `kumosql baseline update` | `kumosql_api::baseline_update` | `kumosql_analysis::baseline` | `kumosql/baseline-update/v1` |
| `metric-diff` | `kumosql metric-diff` | `kumosql_api::metric_diff` | `kumosql_analysis::metrics` | `kumosql/metric-diff/v1` |
| `duplicate-drift` | `kumosql duplicate-drift` | `kumosql_api::duplicate_drift` | `kumosql_refactor::duplicate_drift` | `kumosql/duplicate-drift/v1` |
| `job-lineage-compare` | `kumosql job-lineage-compare` | `kumosql_api::job_lineage_compare` | `kumosql_pipeline::job_reads` | `kumosql/job-lineage-compare/v1` |
| `verify` | `kumosql verify` | `kumosql_api::verify` | `kumosql_refactor::project_reduction` | `kumosql/verify/v1` |
| `apply-plan` | `kumosql apply-plan` | `kumosql_api::apply_plan` | `kumosql_refactor::project_reduction` | `kumosql/apply-plan/v1` |
| `plan-refactor` | `kumosql plan-refactor` | `kumosql_api::plan_refactor` | `kumosql_refactor::project_reduction` | `kumosql/plan-refactor/v1` |
| `suggest-tests` | `kumosql suggest-tests` | `kumosql_api::suggest_tests` | `kumosql_refactor::test_advice` | `kumosql/suggest-tests/v1` |
| `shared-core` | `kumosql shared-core` | `kumosql_api::shared_core` | `kumosql_refactor::shared_core_advice` | `kumosql/shared-core/v1` |
| `config` | `kumosql config` | `kumosql_api::config_report` | `kumosql_api` | `kumosql/config/v1` |
| `assertions` | `kumosql assertions` | `kumosql_api::assertions` | `kumosql_analysis::assertion_audit` | `kumosql/assertions/v1` |
| `usage` | `kumosql usage` | `kumosql_api::usage` | `kumosql_refactor::consumer_usage` | `kumosql/usage/v1` |
| `repeated-work` | `kumosql repeated-work` | `kumosql_api::repeated_work` | `kumosql_analysis::repeated_work` | `kumosql/repeated-work/v1` |
| `find-expression` | `kumosql find-expression` | `kumosql_api::find_expression` | `kumosql_analysis::expression_search` | `kumosql/find-expression/v1` |
| `definition-conflicts` | `kumosql definition-conflicts` | `kumosql_api::definition_conflicts` | `kumosql_pipeline::definition_conflicts` | `kumosql/definition-conflicts/v1` |
| `policy-tags` | `kumosql policy-tags` | `kumosql_api::policy_tags` | `kumosql_pipeline::policy_tags` | `kumosql/policy-tags/v1` |
| `boundary` | `kumosql boundary` | `kumosql_api::boundary` | `kumosql_pipeline::boundary` | `kumosql/boundary/v1` |
| `shared-logic` | `kumosql shared-logic` | `kumosql_api::shared_logic` | `kumosql_analysis::shared_logic` | `kumosql/shared-logic/v1` |
| `filter-pushdown` | `kumosql filter-pushdown` | `kumosql_api::filter_pushdown` | `kumosql_rewrite::filter_pushdown` | `kumosql/filter-pushdown/v1` |
| `report-map` | `kumosql report-map` | `kumosql_api::report_map` | `kumosql_refactor::report_mapping` | `kumosql/report-map/v1` |
| `equivalence-list` | `kumosql equivalence list` | `kumosql_api::equivalence_list` | `kumosql_analysis::equivalences` | `kumosql/equivalence-list/v1` |
| `equivalence-add` | `kumosql equivalence add` | `kumosql_api::equivalence_add` | `kumosql_analysis::equivalences` | `kumosql/equivalence-add/v1` |
| `equivalence-remove` | `kumosql equivalence remove` | `kumosql_api::equivalence_remove` | `kumosql_analysis::equivalences` | `kumosql/equivalence-remove/v1` |
| `equivalence-suggest` | `kumosql equivalence suggest` | `kumosql_api::equivalence_suggest` | `kumosql_analysis::crosswalk` | `kumosql/equivalence-suggest/v1` |
| `data-profile` | `kumosql data-profile` | `kumosql_api::data_profile` | `kumosql_analysis::data_profile` | `kumosql/data-profile/v1` |
| `profile-sql` | `kumosql profile-sql` | `kumosql_api::profile_sql` | `kumosql_analysis::data_profile` | `kumosql/profile-sql/v1` |
| `key-check` | `kumosql key-check` | `kumosql_api::key_check` | `kumosql_analysis::key_check` | `kumosql/key-check/v1` |
| `contracts-check` | `kumosql contracts-check` | `kumosql_api::contracts_check` | `kumosql_checks` | `kumosql/contracts-check/v1` |
| `mine-facts` | `kumosql mine-facts` | `kumosql_api::mine_facts` | `kumosql_analysis::assertion_facts` | `kumosql/mine-facts/v1` |
| `reconcile` | `kumosql reconcile` | `kumosql_api::reconcile` | `kumosql_analysis::reconcile` | `kumosql/reconcile/v1` |
| `rules-check` | `kumosql rules-check` | `kumosql_api::rules_check` | `kumosql_analysis::reconcile` | `kumosql/rules-check/v1` |
| `compare-outputs` | `kumosql compare-outputs` | `kumosql_api::compare_outputs` | `kumosql_analysis::fingerprint` | `kumosql/compare-outputs/v1` |
| `audit-columns` | `kumosql audit-columns` | `kumosql_api::audit_columns` | `kumosql_analysis::audit_columns` | `kumosql/audit-columns/v1` |
| `workbook-view` | `kumosql workbook view` | `kumosql_api::workbook_view` | `kumosql_assets::bi_workbook` | `kumosql/workbook-view/v1` |
| `workbook-find` | `kumosql workbook find` | `kumosql_api::workbook_find` | `kumosql_assets::bi_workbook` | `kumosql/workbook-find/v1` |
| `workbook-tables` | `kumosql workbook tables` | `kumosql_api::workbook_tables` | `kumosql_assets::bi_workbook` | `kumosql/workbook-tables/v1` |
| `workbook-patch` | `kumosql workbook patch` | `kumosql_api::workbook_patch` | `kumosql_assets::bi_workbook` | `kumosql/workbook-patch/v1` |
| `notebook-timeline` | `kumosql notebook timeline` | `kumosql_api::notebook_timeline` | `kumosql_assets::notebook_text` | `kumosql/notebook-timeline/v1` |
| `asset-index-add` | `kumosql asset-index add` | `kumosql_api::asset_index_add` | `kumosql_assets::asset_index` | `kumosql/asset-index-add/v1` |
| `asset-index-refresh` | `kumosql asset-index refresh` | `kumosql_api::asset_index_refresh` | `kumosql_assets::asset_index` | `kumosql/asset-index-refresh/v1` |
| `asset-index-show` | `kumosql asset-index show` | `kumosql_api::asset_index_show` | `kumosql_assets::asset_index` | `kumosql/asset-index-show/v1` |
| `asset-index-ask` | `kumosql asset-index ask` | `kumosql_api::asset_index_ask` | `kumosql_assets::asset_index` | `kumosql/asset-index-ask/v1` |
| `report-dependencies` | `kumosql report-dependencies` | `kumosql_api::report_dependencies` | `kumosql_assets::asset_index` | `kumosql/report-dependencies/v1` |
| `rename-asset` | `kumosql rename-asset` | `kumosql_api::rename_asset` | `kumosql_assets::asset_index` | `kumosql/rename-asset/v1` |
| `replay` | `kumosql replay` | `kumosql_api::replay` | `kumosql_prover::record` | `kumosql/replay/v1` |
| `cache-clear` | `kumosql cache clear` | `kumosql_api::cache_clear` | `kumosql_pipeline::analysis_cache` | `kumosql/cache-clear/v1` |
| `sqlx-config-show` | `kumosql sqlx-config show` | `kumosql_api::sqlx_config_show` | `kumosql_pipeline::sqlx_config` | `kumosql/sqlx-config-show/v1` |
| `sqlx-config-edit` | `kumosql sqlx-config edit` | `kumosql_api::sqlx_config_edit` | `kumosql_pipeline::sqlx_config` | `kumosql/sqlx-config-edit/v1` |
| `schedules` | `kumosql schedules` | `kumosql_api::schedules` | `kumosql_pipeline::workflow_configs` | `kumosql/schedules/v1` |
| `script-lineage` | `kumosql script-lineage` | `kumosql_api::script_lineage` | `kumosql_lineage` | `kumosql/script-lineage/v1` |
| `table-usage` | `kumosql table-usage` | `kumosql_api::table_usage` | `kumosql_refactor::observed_usage` | `kumosql/table-usage/v1` |
| `unused-columns` | `kumosql unused-columns` | `kumosql_api::unused_columns` | `kumosql_pipeline::pipeline` | `kumosql/unused-columns/v1` |
| `workload` | `kumosql workload` | `kumosql_api::workload_report` | `kumosql_refactor::workload` | `kumosql/workload/v1` |
| `model-costs` | `kumosql model-costs` | `kumosql_api::model_costs` | `kumosql_refactor::costs` | `kumosql/model-costs/v1` |
| `measured-savings` | `kumosql measured-savings` | `kumosql_api::measured_savings` | `kumosql_refactor::backtest` | `kumosql/measured-savings/v1` |
| `asof-check` | `kumosql asof-check` | `kumosql_api::asof_check` | `kumosql_checks::asof` | `kumosql/asof-check/v1` |
| `optimize` | `kumosql optimize` | `kumosql_api::optimize_sql` | `kumosql_rewrite::query_optimizer` | `kumosql/optimize/v1` |
| `canonicalize` | `kumosql canonicalize` | `kumosql_api::canonicalize` | `kumosql_prover::canonical` | `kumosql/canonicalize/v1` |
| `difference` | `kumosql difference` | `kumosql_api::difference` | `kumosql_prover::difference_surface` | `kumosql/difference/v1` |
| `certificate` | `kumosql certificate` | `kumosql_api::certificate` | `kumosql_prover::certificate` | `kumosql/certificate/v1` |
| `sample-check` | `kumosql sample-check` | `kumosql_api::sample_check` | `kumosql_prover::synthetic` | `kumosql/sample-check/v1` |
| `sample-data` | `kumosql sample-data` | `kumosql_api::sample_data` | `kumosql_prover::synthetic` | `kumosql/sample-data/v1` |
| `prove-backend` | `kumosql prove-backend` | `kumosql_api::prove_backend` | `kumosql_prover` | `kumosql/prove-backend/v1` |
| `rewrite-rules` | `kumosql rewrite-rules` | `kumosql_api::rewrite_rules` | `kumosql_rewrite::engine` | `kumosql/rewrite-rules/v1` |
| `types` | `kumosql types` | `kumosql_api::query_types` | `kumosql_types::infer` | `kumosql/types/v1` |
| `query-cost` | `kumosql query-cost` | `kumosql_api::query_cost` | `kumosql_analysis::cost` | `kumosql/query-cost/v1` |
| `snapshot-check` | `kumosql snapshot-check` | `kumosql_api::snapshot_check` | `kumosql_types::schema_snapshot` | `kumosql/snapshot-check/v1` |
| `contracts-withdraw` | `kumosql contracts-withdraw` | `kumosql_api::contracts_withdraw` | `kumosql_contracts::withdrawal` | `kumosql/contracts-withdraw/v1` |
| `fd-contracts` | `kumosql fd-contracts` | `kumosql_api::fd_contracts` | `kumosql_analysis::semantic_contracts` | `kumosql/fd-contracts/v1` |
| `stand-ins` | `kumosql stand-ins` | `kumosql_api::stand_ins` | `kumosql_analysis::semantic_contracts` | `kumosql/stand-ins/v1` |
| `semantic-coverage` | `kumosql semantic-coverage` | `kumosql_api::semantic_coverage` | `kumosql_analysis::semantic_coverage` | `kumosql/semantic-coverage/v1` |
| `catalog-import` | `kumosql catalog import` | `kumosql_api::catalog_import` | `kumosql_assets::openmetadata_import` | `kumosql/catalog-import/v1` |
| `catalog-check` | `kumosql catalog check` | `kumosql_api::catalog_check` | `kumosql_assets::semantic_catalog` | `kumosql/catalog-check/v1` |
| `catalog-export` | `kumosql catalog export` | `kumosql_api::catalog_export` | `kumosql_assets::openmetadata_export` | `kumosql/catalog-export/v1` |
| `capabilities` | `kumosql capabilities` | `kumosql_api::capabilities` | `kumosql_api` | `kumosql/capabilities/v1` |

The request documents of `business-checks` and `cube-plan`, the `output-spec` document `cube-plan --outputs` reads, and the plan file of `apply-plan` have their own schemas in
`crates/kumosql-api/schemas/v1/requests/`. The `kumosql/error/v1` document of a failed run has a
schema (`kumosql schema error`) but no command line of its own.

## Input formats

`inputs` in `capabilities` names these ids.

| Id | Accepts |
| --- | --- |
| `sql` | SQL or SQLX text, a local file, or - for stdin |
| `dataform-project` | A Dataform project folder of SQLX, SQL and JavaScript files |
| `malloy-dir` | A folder of .malloy files |
| `malloy-text` | Malloy source text passed inline or on stdin |
| `table-schema` | Table schemas as CREATE TABLE DDL, JSON or YAML table metadata (field lists or column maps keyed by column name), or INFORMATION_SCHEMA.COLUMNS rows (CSV, JSON, JSON lines); a table may carry `column_source` (`declared`, `snapshot`, `inferred_from_usage`) |
| `contracts` | A contract manifest (JSON or YAML) or a saved kumosql/facts/v1 report |
| `documented-keys` | Markdown files with YAML front matter, or YAML files, holding a keys mapping of table names to key columns, or a folder of them |
| `proof-record` | A kumosql/proof-record/v1 file written by prove --record |
| `proof-certificate` | A certificate of one rewrite (JSON) written by certificate --save |
| `request-json` | One versioned kumosql/<command>-request/v1 JSON document |
| `profiles-json` | Saved data profiles (one profile, a list, or {"profiles": [...]}) |
| `compiled-graph-json` | The JSON printed by dataform compile --json |
| `job-history` | A job history export (JSON, JSON lines or CSV), a job manifest, or a folder of them |
| `job-lineage-table` | A staged table of what jobs read, one row per job, referenced table and column (CSV or JSON lines; Parquet is not read), with a configurable column mapping for job id, table, column, user, time and destination |
| `usage-table` | A table usage file (CSV or JSON); also read as a usage-export |
| `usage-export` | Readers outside the project: a kumosql/usage/v1 document, rows of consumer, consumer_type, table, columns, last_seen and frequency (CSV, JSON or JSON lines), an INFORMATION_SCHEMA.JOBS export, a kumosql assets report, or a Tableau workbook or notebook |
| `suppressions-file` | A file of finding suppressions (YAML or JSON), each by fingerprint, model pair or glob with a reason and an optional expiry date |
| `tableau-workbook` | A Tableau .twb or .twbx workbook, or a JSON column list |
| `notebook` | A Jupyter notebook, or a folder of them |
| `malloy-run-file` | A .malloy file holding run: statements |
| `json-input` | Command-specific JSON from a file, an inline argument or stdin (tables, keys, workloads, statistics, thresholds, bindings, schema snapshots) |
| `git-revision` | A git revision of a local repository (a branch, tag, commit id or origin/main), read read-only from the object store in place of a project folder |
| `known-differences` | A YAML or JSON file of accepted differences between an old and a new model (id, models, columns, predicate, expected size, reason, owner) |
| `cost-stats` | A table statistics export for cost estimates: bq show --format=json output, INFORMATION_SCHEMA TABLE_STORAGE, TABLES or PARTITIONS rows, or key profiles with approx_count_distinct (CSV, a JSON array or JSON lines) |
| `dry-run-bytes` | A file mapping an action key or a query hash to the bytes a dry run reported (CSV, JSON rows or a JSON object) |
| `output-spec` | An output spec (YAML or JSON, kumosql/output-spec/v1): the outputs a report needs, each a Malloy source with group-by paths, row filters and measures, or merged families; or, flat, a product's conformed dimensions and measures inheriting their row family, dimensions and roles from their source (spec_defaults or a semantic.yaml catalog); read over a Malloy model folder |
| `reduction-plan` | A kumosql/plan/v1 JSON file: the outputs to keep and an ordered list of steps (reduce, extract_shared_model, edit, apply_cube_plan, replace_stand_in) to apply in memory (schema: kumosql schema apply-plan, `$defs.plan`) |
| `openmetadata-entities` | OpenMetadata entity documents (JSON or YAML): one entity, a list, an API list response, a kumosql OpenMetadata export bundle, or a folder of them; read locally, never fetched |
| `stand-in-contracts` | kumosql/stand-in/v1 contracts (YAML or JSON, one per file) or header-less equivalence files (version: 1 and a contracts list), as files or folders: a stand-in table, its canonical table, keys and mapped columns (names or expressions), with optional scopes, grouping, pivot or a stand-in function |
| `fd-contracts` | kumosql/fd-contract/v1 contracts (YAML or JSON) or header-less functional dependency specs, as files or folders |
| `boundary-file` | A YAML or JSON file naming the producers and consumers outside the repository, with the local files that hold their SQL, Malloy or other text (paths relative to the file) |
| `crosswalk` | The saved crosswalk: equivalences.json (equal) and crosswalk.json (differs, missing) in the KumoSQL data folder or the folder given with --data-dir |
| `data-file` | Rows in a local file: CSV or TSV with a header line, a JSON array of objects, or JSON lines (at most 256 MB) |
| `duckdb-database` | A local DuckDB database file, read by the DuckDB program the user installed |
| `asset-index` | A saved asset index (kumosql asset-index add): one local JSON file of who reads, writes, defines and names each table |
| `report-dependencies` | Tables that reports read, declared in version 1 JSON |
| `rename-plan` | A rename plan saved with kumosql rename-asset --output, or OLD NEW pairs (text, YAML or JSON) |
| `semantic-catalog` | A semantic catalog (kumosql/catalog/v1, YAML or JSON): domains, glossaries, data products, metrics and annotations |
| `sqlx-config-plan` | A plan saved with kumosql sqlx-config edit --output (JSON) |
| `dataform-schedules` | Workflow or release configurations as the Dataform API lists them (workflowConfigs, releaseConfigs), or the same lists in YAML or JSON |
| `table-sizes` | The size of each table: a JSON object of table names, each with rows and optionally bytes, bytes by column (columns) and column types (types) |
| `conventions-file` | A YAML file of rules for new models: name prefix and pattern, required tags, description and schema |
| `sql-definitions` | CREATE VIEW, FUNCTION and PROCEDURE statements (.sql files or folders), or an INFORMATION_SCHEMA.VIEWS or ROUTINES export (JSON, JSON lines or CSV) |
| `column-docs` | Column documentation kept outside the project: folders of Markdown pages with a table of columns, or a JSON or YAML object of table.column names with their attributes |
| `file-columns` | The columns of loaded files: a JSON object of file URIs, each with a list of columns |
| `change-log` | Deployed changes (JSON or JSON lines): id, deployed_at, nodes and optionally title, kind, reverted_at and predicted_saving |
| `overlap-runs` | Recorded runs of a period overlap check (JSON): check, result, snapshot and observed_at |
| `reconcile-rules` | Named known-difference rules (YAML or JSON): each a name, a predicate over the joined rows l and r, the date it was verified, and optionally how many rows it explained |

## Library modules and their commands

Every public module of the analysis crates (`kumosql-analysis`, `kumosql-refactor`,
`kumosql-pipeline`, `kumosql-checks`) is listed once: with the command that exposes it, or with the
reason it has none. The test above reads this table and fails when a `pub mod` of those crates is
missing here, when a row names a module that no longer exists, when a command name is unknown, or
when a row has neither a command nor a reason. Adding a public analysis to the library therefore
means adding a command or writing down why not.

| Module | Command | Exception |
| --- | --- | --- |
| `kumosql_analysis::assertion_audit` | `assertions` | |
| `kumosql_analysis::assertion_facts` | `facts`, `mine-facts` | |
| `kumosql_analysis::audit_columns` | `audit-columns`, `compare-outputs`, `reconcile` | |
| `kumosql_analysis::baseline` | `baseline-write`, `baseline-update`, `untangle` | |
| `kumosql_analysis::cost` | `change-report`, `untangle`, `cube-plan`, `query-cost` | |
| `kumosql_analysis::crosswalk` | `equivalence-suggest` | |
| `kumosql_analysis::cube_existing` | `cube-plan` | |
| `kumosql_analysis::cube_plan` | `cube-plan` | |
| `kumosql_analysis::cube_semantic` | `cube-plan` | |
| `kumosql_analysis::data_profile` | `data-profile`, `profile-sql` | |
| `kumosql_analysis::duckdb_executor` | `data-profile`, `key-check`, `reconcile`, `rules-check`, `contracts-check` | |
| `kumosql_analysis::duplicates` | `duplicates` | |
| `kumosql_analysis::equivalences` | `equivalence-list`, `equivalence-add`, `equivalence-remove` | |
| `kumosql_analysis::expression_search` | `find-expression` | |
| `kumosql_analysis::fingerprint` | `fingerprint-sql`, `compare-outputs` | |
| `kumosql_analysis::incremental` | `incremental` | |
| `kumosql_analysis::join_sql` | `key-check-sql`, `key-check` | |
| `kumosql_analysis::joinorder` | `join-order` | |
| `kumosql_analysis::key_check` | `key-check-sql`, `key-check` | |
| `kumosql_analysis::known_differences` | `semantic-parity`, `reconcile-sql`, `reconcile` | |
| `kumosql_analysis::malloy_serving` | `serve` | |
| `kumosql_analysis::model_overlap` | `suggest-tests` | |
| `kumosql_analysis::model_reuse` | `model-reuse` | |
| `kumosql_analysis::metrics` | `metric-definition`, `metric-diff`, `metric-candidates`, `metric-consistency`, `metric-acknowledge` | |
| `kumosql_analysis::overlap` | `overlap` | |
| `kumosql_analysis::reconcile` | `reconcile-sql`, `reconcile`, `rules-check` | |
| `kumosql_analysis::reconcile_rules` | `reconcile`, `rules-check` | |
| `kumosql_analysis::repeated_work` | `repeated-work` | |
| `kumosql_analysis::report_map` | `report-map` | |
| `kumosql_analysis::rollups` | `rollups` | |
| `kumosql_analysis::saved_results` | `data-profile`, `key-check`, `reconcile`, `rules-check` | |
| `kumosql_analysis::semantic_contracts` | `fd-contracts`, `stand-ins` | |
| `kumosql_analysis::contract_tables` | | Contract table name resolution (exact key, Dataform naming settings, unique table name, logical names): used by `fd-contracts`, `stand-ins`, the MCP tools `check_fd_contracts` and `check_stand_ins` (`logical_tables`, `logical_tables_text`, or `semantic.logical_tables`) and the stand-in rewrites of `reduce`, `verify`, `apply-plan` and `plan-refactor` (`--logical-tables` or `semantic.logical_tables`). |
| `kumosql_analysis::semantic_coverage` | `semantic-coverage` | |
| `kumosql_analysis::semantic_parity` | `semantic-parity` | |
| `kumosql_analysis::shared_core` | `shared-core` | |
| `kumosql_analysis::shared_logic` | `shared-logic` | |
| `kumosql_analysis::source_grain` | `table-profile` | |
| `kumosql_analysis::stand_in_discovery` | `suggest-tests` | |
| `kumosql_analysis::table_roles` | `table-profile` | |
| `kumosql_analysis::untangle` | `untangle` | |
| `kumosql_analysis::untangle_drift` | `untangle` | |
| `kumosql_analysis::untangle_groups` | `untangle` | |
| `kumosql_analysis::untangle_noise` | `untangle` | |
| `kumosql_analysis::value_containment` | `containment` | |
| `kumosql_analysis::view_candidates` | `view-candidates` | |
| `kumosql_checks::asof` | `asof-check` | |
| `kumosql_checks::calendar` | `business-checks` | |
| `kumosql_checks::periods` | `business-checks` | |
| `kumosql_checks::reconciliation` | `business-checks` | |
| `kumosql_checks::relational` | `business-checks` | |
| `kumosql_pipeline::actions` | `actions` | |
| `kumosql_pipeline::analysis_cache` | `cache-clear` | |
| `kumosql_pipeline::boundary` | `boundary` | |
| `kumosql_pipeline::column_docs` | `column-docs` | |
| `kumosql_pipeline::compiled_input` | | Support module: reads a compiled graph (`--compiled`) for every project command. |
| `kumosql_pipeline::conventions` | `shared-models` | |
| `kumosql_pipeline::coverage` | `coverage` | |
| `kumosql_pipeline::cycles` | `pipeline-graph` | |
| `kumosql_pipeline::definition_conflicts` | `definition-conflicts` | |
| `kumosql_pipeline::docs_keys` | `table-profile` | |
| `kumosql_pipeline::error` | | Support module: error types. |
| `kumosql_pipeline::fact_propagation` | `facts-propagate` | |
| `kumosql_pipeline::generated_files` | | Support module: the generated-file header marker. Its files are listed in the `generated_files` member of `actions`, and `reduce` and `consolidate` leave them alone unless `--include-generated` is given. |
| `kumosql_pipeline::git_repo` | | Reads a project from a git remote, which is an external connection the offline command line never makes. Callers pick a remote through the library. |
| `kumosql_pipeline::git_snapshot` | | Support module: reads a git revision of a local repository, read-only, for `change-report` and `untangle`. |
| `kumosql_pipeline::graph` | `pipeline-graph` | |
| `kumosql_pipeline::impact` | `impact` | |
| `kumosql_pipeline::includes_eval` | | Support module: the safe-subset evaluator of `includes/` helpers, for the loader. |
| `kumosql_pipeline::incremental_execution` | `incremental` | |
| `kumosql_pipeline::job_reads` | `job-lineage-compare` | |
| `kumosql_pipeline::job_sql` | `lineage` | |
| `kumosql_pipeline::join_types` | `project-checks` | |
| `kumosql_pipeline::js_project` | | Support module: reads Dataform JavaScript without running it, for the loader. |
| `kumosql_pipeline::js_tokens` | | Support module: tokenizer for Dataform config blocks. |
| `kumosql_pipeline::lineage` | `lineage` | |
| `kumosql_pipeline::lineage_filters` | `lineage` | |
| `kumosql_pipeline::lineage_logic` | `lineage` | |
| `kumosql_pipeline::lineage_status` | `lineage` | |
| `kumosql_pipeline::lineage_table` | `warehouse-lineage` | |
| `kumosql_pipeline::known_lineage` | | Support module: `--known-lineage` of `lineage`, `impact`, `unused-columns`, `schema-change`, `change-report`, `ci-check`, `mcp serve` and `mcp call`. |
| `kumosql_pipeline::loader` | | Support module: loads a project for every project command. |
| `kumosql_pipeline::malloy` | `table-profile` | |
| `kumosql_pipeline::malloy_check` | `check-malloy` | |
| `kumosql_pipeline::malloy_model` | `malloy`, `malloy-resolve` | |
| `kumosql_pipeline::pipeline` | `unused-columns` | |
| `kumosql_pipeline::policy_tags` | `policy-tags` | |
| `kumosql_pipeline::procedures` | | Support module: stored procedure bodies for lineage. |
| `kumosql_pipeline::project_checks` | `project-checks` | |
| `kumosql_pipeline::project_discovery` | | Support module: finds the Dataform project under a repository root and the folders skipped. |
| `kumosql_pipeline::schema_types` | | Support module: column types and partitioning of a schema file, for `check`, `types`, `query-cost` and `profile-sql`. |
| `kumosql_pipeline::ratios` | `check`, `project-checks` | |
| `kumosql_pipeline::schema_change` | `schema-change` | |
| `kumosql_pipeline::schema_file` | | Support module: the parser behind `--schema`. |
| `kumosql_pipeline::schema_infer` | `infer-schema` | |
| `kumosql_pipeline::session` | | Application project session; see `project-session.md`. |
| `kumosql_pipeline::sqlutil` | | Support module: SQL helpers. |
| `kumosql_pipeline::sqlx_config` | `sqlx-config-show`, `sqlx-config-edit` | |
| `kumosql_pipeline::table_profile` | `table-profile` | |
| `kumosql_pipeline::targeted` | `lineage`, `impact` | |
| `kumosql_pipeline::templates` | | Support module: Dataform template expansion. |
| `kumosql_pipeline::to_sqlx` | `to-sqlx` | |
| `kumosql_pipeline::transforms` | `transforms` | |
| `kumosql_pipeline::types` | | Support module: shared types. |
| `kumosql_pipeline::udf_model` | | Support module: user-defined function model for the loader. |
| `kumosql_pipeline::view_definitions` | | Support module: `--views` of `lineage`, `impact`, `unused-columns` and the other commands that trace columns. Reading definitions from BigQuery is not in the CLI, which has no network access. |
| `kumosql_pipeline::warehouse_schema` | | Support module: warehouse schema snapshot type; `--schema` reads schemas. |
| `kumosql_pipeline::workflow_configs` | `schedules` | |
| `kumosql_pipeline::writers` | `lineage` | |
| `kumosql_refactor::advisor` | `advisor` | |
| `kumosql_refactor::assumed_facts` | `reduce`, `verify`, `apply-plan`, `consolidate`, `model-reuse`, `prove-models` | |
| `kumosql_refactor::backtest` | `measured-savings` | |
| `kumosql_refactor::catalogs` | | Application state: saved catalogs. |
| `kumosql_refactor::change_report` | `change-report` | |
| `kumosql_refactor::column_origins` | `minimize`, `reduce` | |
| `kumosql_refactor::ci_check` | `ci-check` | |
| `kumosql_refactor::consolidate` | `consolidate` | |
| `kumosql_refactor::consumer_usage` | `usage` | |
| `kumosql_refactor::cost_model` | | Support module: cost model parameters and pricing; no standalone report. |
| `kumosql_refactor::costs` | `advisor`, `model-costs` | |
| `kumosql_refactor::cube_sqlx` | `cube-plan` | |
| `kumosql_refactor::data_sources` | | Application state: saved data sources. |
| `kumosql_refactor::duplicate_drift` | `duplicate-drift` | |
| `kumosql_refactor::incremental_fit` | `advisor` | |
| `kumosql_refactor::live_insights` | | Application view over a loaded project and its job history; the analyses under it have commands (`change-report`, `advisor`, and `repeated-work --jobs` for the measured cost and reach of repeated work). |
| `kumosql_refactor::materialization` | `advisor` | |
| `kumosql_refactor::metric_proof` | `metric-proof` | |
| `kumosql_refactor::minimizer_identity` | `minimize` | |
| `kumosql_refactor::observed_usage` | `table-usage` | |
| `kumosql_refactor::opportunities` | | Ranking over recommendation records an application keeps. |
| `kumosql_refactor::pipeline_equivalence` | `prove-models`, `consolidate`, `reduce` | |
| `kumosql_refactor::project_reduction` | `reduce`, `verify`, `apply-plan`, `plan-refactor`, `consolidate` | |
| `kumosql_refactor::proof_tiers` | `consolidate`, `shared-models`, `suggest-tests` | |
| `kumosql_refactor::proposal_readiness` | | Readiness gate for proposals in an application review flow. |
| `kumosql_refactor::query_sources` | | Support module: table reads of SQL; `lineage` and `assets` report them. |
| `kumosql_refactor::recommendations` | | Record type for application recommendation views. |
| `kumosql_refactor::reduction_app` | | Request validation for an application page; `reduce` covers the analysis. |
| `kumosql_refactor::refactor` | | Interactive refactor session over protected and editable tables; `reduce` and `minimize` are the one-shot forms. |
| `kumosql_refactor::report_mapping` | `report-map` | |
| `kumosql_refactor::repositories` | | Application state: connected repositories. |
| `kumosql_refactor::savings` | | Ledger of accepted changes kept by an application; `measured-savings` measures changes from a file. |
| `kumosql_refactor::scope_queries` | | Application state: scope conditions. |
| `kumosql_refactor::scopes` | | Application state: saved scopes. |
| `kumosql_refactor::shared_core_advice` | `shared-core` | |
| `kumosql_refactor::shared_model_advice` | `shared-models` | |
| `kumosql_refactor::shared_models` | `shared-models` | |
| `kumosql_refactor::sqlx_project` | `to-sqlx` | |
| `kumosql_refactor::sqltools` | | Support module: SQL helpers. |
| `kumosql_refactor::static_advice` | `advisor` | |
| `kumosql_refactor::table_minimizer` | `minimize` | |
| `kumosql_refactor::tags` | | Application state: tags. |
| `kumosql_refactor::test_advice` | `suggest-tests`, `plan-refactor` | |
| `kumosql_refactor::util` | | Support module: text helpers. |
| `kumosql_refactor::workload` | `workload` | |
| `kumosql_refactor::workspace` | | Application state: where saved settings live. |

## Crates

Each crate under `crates/` is listed. `yes` crates have their modules in the table above. Others
are engines, data types or hosts whose analyses reach the command line through the commands named
here, or that have no analysis to expose.

| Crate | Scanned | Commands or reason |
| --- | --- | --- |
| `kumosql` | no | Facade crate re-exporting the libraries. |
| `kumosql-analysis` | yes | |
| `kumosql-api` | no | The host library the commands run through. |
| `kumosql-assets` | no | Asset readers behind `assets` and `semantic-parity`. |
| `kumosql-bq` | no | BigQuery client: an external connection the offline command line never makes. |
| `kumosql-checks` | yes | |
| `kumosql-cli` | no | Argument parser over `kumosql-api`. |
| `kumosql-contracts` | no | Contract engine behind `contracts-admit`, `contracts-withdraw`, `fd-contracts`, `stand-ins`, `prove`, `facts-propagate` and `cube-plan`. |
| `kumosql-core` | no | Shared error, path and version helpers. |
| `kumosql-duckdb` | no | Translator behind `translate-duckdb`, and the DuckDB backend behind `--duckdb`. |
| `kumosql-eval` | no | In-memory evaluator behind `eval` and the checks on local rows. |
| `kumosql-facts` | no | Fact graph behind `facts`, `facts-propagate` and `contracts-admit`. |
| `kumosql-googlesql-fixtures` | no | Test fixtures. |
| `kumosql-lineage` | no | Script interpreter behind `script-lineage`. `lineage` reports the lineage of a project from `kumosql_pipeline`. |
| `kumosql-mcp` | no | The server and tools behind `mcp serve`, `mcp tools` and `mcp call`, and the project checks of `check`, `project-checks` and `snapshot-check`. |
| `kumosql-pipeline` | yes | |
| `kumosql-protocol` | no | Wire types for the inline protocol. |
| `kumosql-prover` | no | Equivalence prover behind `prove`, `query-containment`, `simplify-fd`, `ties`, `canonicalize`, `difference`, `sample-check`, `sample-data` and `prove-backend`. |
| `kumosql-refactor` | yes | |
| `kumosql-regression-bench` | no | Benchmark harness. |
| `kumosql-rewrite` | no | Verified rewrites behind `rewrite`, `optimize`, `rewrite-rules` and `fix`. |
| `kumosql-sql` | no | Parser and formatter behind `format`, `sql-complexity`, `sql-validate` and `sql-script`. |
| `kumosql-types` | no | Type checker behind `check`, `types`, `snapshot-check` and the lint of `project-checks`. |
