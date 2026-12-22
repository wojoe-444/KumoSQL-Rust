### Fixed

- **`reduce` shows what it could not prove.** A move tried from the answer that the prover neither proved nor refuted, or proved without admission, is now listed under `unproven` with its files, diff and check queries, instead of only a name and a reason. Rewrites left out after writing the patch back, already documented under `unproven`, now appear in the command's output too.
