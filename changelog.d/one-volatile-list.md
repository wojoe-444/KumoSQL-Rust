### Fixed

- **One list of volatile functions.** `CURRENT_USER`, `SESSION_USER`, `NEWID`, `UUID`, key, ciphertext and model-output functions are now treated as changing between runs by every check, not only by the prover: table profiles, stand-in mappings, incremental checks, `rows_filtered`, lineage and ratio/partition checks had their own shorter lists.
