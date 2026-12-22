### New

- **Unused CTE columns.** `rewrite` and `minimize` drop columns a CTE computes that nothing reads (`prune_unused_cte_columns`), through chains of CTEs, and prove the result.
- **Grouped derived tables.** The prover no longer treats an unread aggregate output of a grouped subquery or CTE as a difference.
