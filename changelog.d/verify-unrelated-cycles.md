### Fixed

- **`verify` no longer fails on unrelated dependency cycles.** An incremental table that reads `${self()}`, or actions that read each other, made every output `unknown` when no kept output read them. Such cycles are now listed in `skipped_cycles`; one the head touches still makes the verdict `unknown`.
- **A changed kept-as-written action fails only its readers.** Editing an incremental table in `verify` no longer marks every other output `unknown`.
