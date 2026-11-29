# Local browser UI

Open an existing Dataform or SQL project to browse its graph, inspect lineage and impact, and review available analysis views.

```sh
kumosql ui --offline --project path/to/project
```

The server listens on `127.0.0.1` and uses a per-process session token. Use `--no-browser --port 0 --print-port` to start it without opening a browser and print the chosen port. Use `--home DIR` to keep settings and cached data in a separate directory.

Add `--job-sql PATH` with `--project` to include scheduled jobs in the graph. To open a Git repository, use `--git URL` and select a branch with `--branch`. For Git diagnostics, `kumosql ui --diagnose-repo URL --branch BRANCH` runs the load once and prints a bounded, redacted report without starting the server. `--lookup PLACEHOLDER` resolves a logged placeholder using the local redaction map.

## Smoke test

```sh
kumosql smoke --no-browser
kumosql smoke --browser auto
```

The first run uses the built-in fixture offline and exercises the server. The second also needs an installed Chromium-based browser. It exercises the main pages, graph views, and Settings and reports page or request errors. See the [server command reference](../README.md#servers) for browser paths, timeouts, and reports.
