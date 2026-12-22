### New

- **`kumosql sqlx-config` shows and edits the config blocks of many `.sqlx` files.** `sqlx-config edit shop 'labels.team = "finance" where type in (table, view)'` shows a diff per file and writes only with `--apply`. Everything the edit does not touch stays the same, and a file whose value only Dataform can compute is refused. See [config blocks and schedules](docs/cli.md#config-blocks-and-schedules).
- **`kumosql schedules` says which models each production schedule of a Dataform project runs**, and which models no schedule runs. It reads the workflow and release configurations from files. `--fail-on unscheduled` and `--fail-on unresolved` make it a gate.
