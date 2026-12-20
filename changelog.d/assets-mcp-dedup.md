### Changed
- Unify insertion-ordered `J` JSON builder and bounded `Answer` renderer (including `cursor`, `hard_cap`, and `reference`) in `kumosql-assets`, removing ~1,100 duplicate lines from `kumosql-mcp` and the `tools/assets.rs` conversion bridge.
- Deduplicate and execute workbook `rename::apply_plan` patch chains in a single pass, fixing self-join duplicate-entry refusal.
