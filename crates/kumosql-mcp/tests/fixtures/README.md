# dataform-logs

Google Cloud Platform's public Dataform sample for Cloud Logging exports (Apache-2.0, licence in
`dataform-logs/LICENSE`) at commit `2dd8565557e043e25d16df8f7743b9e69374d6f3`, copied unchanged from the KumoSQL
reference's `tests/fixtures/bq_corpora/` copy: 107 `.sqlx` files (106 models and one declaration),
`includes/constants.js` and `dataform.json`. The directory was renamed from its original name; the file contents
were not edited.

`tests/dataform_logs_bench.rs` asks the agent-facing server the reference's standard analyst questions about it
(`tools/agent_floor.py`) and checks every answer's size and latency bounds, fully offline.