### New

- **`model-reuse` sees past side lookups.** A model that `LEFT JOIN`s a CTE or derived table with one row per join key (`GROUP BY` or `DISTINCT`) can now answer a query that does not need the joined columns. The prover removes such a join itself, so `prove` benefits too. When uniqueness is not established, the replacement is printed under `unproven` with a check query that counts the repeated rows.
