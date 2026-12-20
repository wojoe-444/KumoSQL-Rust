### Changed

- **Rebalanced `metric-candidates` default signal weights.** Lowered `name` weight from `0.50` to `0.40` and raised `meaning` weight from `0.25` to `0.35` (keeping `description` at `0.15`, `consumers` at `0.10`, `DEFAULT_PAIR_THRESHOLD` at `0.40`, and `DEFAULT_SPLIT_THRESHOLD` at `0.50`). Exact-name-only matches still appear as candidate pairs at the `0.40` floor, while multi-member clusters require at least one confirming signal (`meaning`, `description`, or `consumers`) to survive splitting. Meaning-backed pairs with closely related names now score higher and stay together.

### New

- **Bounded proof budgeting for `metrics consistency --prove`.** Added `--max-proofs <N>` (default `25` when `--prove` is enabled; `0` = unlimited) and prioritized proofs by cluster rank score highest first. The `kumosql/metric-consistency/v1` document reports optional `settings.max_proofs`, `summary.proofs_attempted`, and `summary.proofs_skipped` additively, and Markdown output notes when pairs are skipped due to the proof budget. The Python binding accepts `max_proofs`.
- **Declaration target support in `semantic-parity --model` / `--replaces`.** When `--replaces` or `--model` names a Dataform `declaration`, `semantic-parity` now compares it as ``SELECT * FROM `<key>` `` when `--schema` supplies its columns, and returns an actionable error explaining that the declaration has no SQL (suggesting `--schema` or passing SQL directly) when no columns are available.
