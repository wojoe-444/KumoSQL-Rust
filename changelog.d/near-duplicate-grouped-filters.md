### New

- **Shared models for grouped near duplicates with different filters.** `shared-models --near-duplicates` groups the shared model by the filtered columns too, and each caller filters and, where needed, combines the finer groups (SUM of SUM and of COUNT, MIN, MAX, AVG from a sum and a count, 0 for a count over no rows), with HAVING in the callers. Groups that are not proved offer candidate SQL and a check query.
