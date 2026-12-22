### New

- **`mcp call` reads what `mcp serve` reads.** It takes the same input flags: job SQL, schema snapshots, docs, column attributes, boundary files, rules, saved results, an asset index and a data folder. It also uses `schema` and `compiled` of `kumosql.yaml`. The tools `rules_list`, `references` and `crosswalk_lookup` can now be called too.
- **A wider search for counterexamples.** `prove`, `prove-backend`, `query-containment`, `metric-proof` and `contracts-withdraw` take `--search-rows`, `--search-trials` and `--search-seed`. Use them when `unknown` says to raise the search bound.
- **`query-containment` can admit a proof.** `--columns-by-position` says that you rely on column positions, and `--contracts` and `--admit` accept the premises of the proof. Without them nothing is admitted, as before.
- **`change-report --overlaps`** lists the tables that already compute what an added or modified model computes.
- **`coverage --jobs` and `--verdicts`** count the reads in job history and score a sample of impact reports that somebody reviewed.
