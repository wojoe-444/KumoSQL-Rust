# Follow your data

Your Rust program can open a Dataform project or a folder of SQL files. KumoSQL can trace where a column gets its values and show which downstream tables could be affected by a change.

See [project analysis and lineage](../docs/pipeline-analysis.md) for the Rust API.

KumoSQL can also work out which models each production schedule runs, using release naming overrides and leaving out disabled actions. It reads BigQuery policy tags declared on columns and nested fields too. See [production schedules](../docs/pipeline-analysis.md#production-schedules) and [policy tags](../docs/pipeline-analysis.md#policy-tags).
