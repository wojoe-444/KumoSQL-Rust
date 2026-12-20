### Changed
- Consolidate `kumosql-api` `Command` metadata via `define_commands!` (single source of truth for all 78 variants, `ALL`, `name`, `from_name`, `takes_sensitive_inline_input`, `schema_id`, and `json_schema`).
- Centralize bounded UTF-8 stream readers and `ContractPolicy` in `kumosql-api/src/input.rs` and migrate `business`, `containment_input`, and `cube_plan`.
