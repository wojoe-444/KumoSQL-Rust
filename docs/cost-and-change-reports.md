# Cost and change reports

Load the base and proposed projects as `kumosql::pipeline::Pipeline` values. Pass them to `kumosql::refactor::change_report::build_change_report` with `change_report::ReportOptions`. The report combines available evidence about changed definitions, output behavior, downstream consumers, and cost.

Use `kumosql::refactor::costs` to process saved BigQuery job records. Use `kumosql::refactor::ci_check::build_check` for a structured check and `render_comment` for a Markdown review comment.
