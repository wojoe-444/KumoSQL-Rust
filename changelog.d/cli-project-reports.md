### New

- **Seven library analyses are now commands.** `kumosql find-expression` finds every model that computes an expression; `definition-conflicts` lists terms that mean different things in different models and Malloy sources; `policy-tags` lists declared BigQuery policy tags; `boundary` reports producers and consumers outside the repository; `shared-logic` proposes shared models for repeated SELECTs with proofs; `filter-pushdown` finds filters every reader of a model applies; and `report-map` maps a SQL report's columns onto a Malloy model and drafts the query. Each takes `--compiled`, `--schema` and the `kumosql.yaml` defaults, and has a versioned JSON schema.

### Fixed

- **Malloy fields are compared in definition conflicts.** `definition_conflicts::check_project` with the pipeline's own profiles reported every Malloy dimension and measure as "could not be profiled". The new `PipelineProfiles` profiles them, so a measure is grouped with the models that define the term the same way.
- **Filter pushdown counts reads without a destination table.** `find_upstream_filter_proposals` ignored observed reads that wrote no table (a plain SELECT job), so it could propose a filter that such a reader does not apply. They are now readers with unknown filters, which refuses the proposal.
