### New

- **`incremental --timeout-seconds N`.** The search for a counterexample always stopped after 30 seconds, so a larger `--seeds` could be cut short. The limit can now be set, and a search that hits it says how many of its sequences it tried.

### Changed

- **Rust API.** `Request::Incremental` has the field `timeout_seconds`.
