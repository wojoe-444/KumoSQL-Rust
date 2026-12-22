### Changed

- **`plan-refactor` and `reduce` no longer discard a whole stage or batch for one failure.** A stage that does not prove is tried in parts, each proved together with the parts already kept, and `reduce` keeps the groups of rewrites that re-prove together. What is left out is reported in `unproven` with its files, diff and a check query per output.
