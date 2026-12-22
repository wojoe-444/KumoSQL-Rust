### New

- **Shared models for DISTINCT near duplicates.** `shared-models --near-duplicates` shares the rows of variants that differ in `DISTINCT`, or are `DISTINCT` over different columns or filters, and each caller keeps its own `DISTINCT`.
