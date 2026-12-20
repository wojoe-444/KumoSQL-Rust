### Changed

- **Fast PR CI + nightly heavy suites**: Pull requests now run `rustfmt`, `clippy`, fast workspace `--lib` unit tests, and scoped Python bindings checks; full integration tests, doc tests, the 10k-script lineage oracle, feature profiles, Windows/macOS matrices, Lean replay, Arrow/C/Web/packaged consumers, and multi-platform wheel builds now run nightly (`0 6 * * *` UTC) and on manual dispatch (plus version tags for wheels).
