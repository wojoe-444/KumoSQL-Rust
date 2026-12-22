### Fixed

- **Shared cores across staging mirrors.** `kumosql shared-core` now reads a mirror that joins its source to itself or to its own previous rows (`${self()}`) as a copy of that source, so models on the mirror and models on the source share one cluster without a `--stand-ins` file.
