### Fixed

- **`simplify-fd` table-name casing**: Aligned lowercased `facts` / `SchemaFile` table keys unambiguously to SQL query table spellings in `simplify-fd` without weakening case-sensitive prover semantics.
- **`prove` `unknown_reason` location**: Made `locate_difference()` skip case-only CTE, alias, and column spelling differences first so real expression blockers are pinpointed (falling back to exact diff when only case differs).
- **`reduce` partial reduction around cycles**: Pinned genuinely cyclic models as fixed leaves in `reduce_project()` so the acyclic remainder of a project still reduces cleanly instead of aborting the whole run.
