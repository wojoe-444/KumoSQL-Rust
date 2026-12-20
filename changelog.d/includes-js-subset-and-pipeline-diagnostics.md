### New
- Support backslash escapes (including line continuations and escaped quotes, backticks, and `$` inside template literals), `if` / `else if` / `else` branches with JS-style truthiness and block-scoped `const`/`let` updates, and flat object destructuring bindings and parameters in the safe `includes/*.js` static evaluator.

### Fixed
- Preserve template literals containing `${...}` interpolations when stripping JavaScript comments so embedded quotes, escapes, and `//` sequences are not altered.
- Reconcile `pipeline-graph`'s top-level `cycles` list with `cycle_details`: exclude strongly connected components whose static cycles are all classified as benign (unless observed edges add a separate edge inside the component), and populate `line` for plain SQL self-read cycle origins while ignoring line comments.
- Report a sanitized `bad_input` diagnostic when `warehouse-lineage` receives a non-empty job-history file whose rows contain no recognizable `query` text field or destination table.
- Report `{attempted} pair(s) attempted ({proven} proven equivalent)` instead of `{attempted} pair(s) proved` in `metrics consistency` Markdown proof-budget summaries.
