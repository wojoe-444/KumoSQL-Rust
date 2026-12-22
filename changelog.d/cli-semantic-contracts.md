### New

- **Commands that check your contracts against the project.** `kumosql fd-contracts` finds the tables, tie-breakers and readers of functional dependency contracts. `kumosql stand-ins` lists the readers of stand-in tables and whether they could read the canonical table. `kumosql semantic-coverage` reports how much of the project the Malloy models, output specs and catalog cover. All three have gates for CI. See [checking contracts](docs/cli.md#checking-contracts).
- **`kumosql contracts-withdraw` says what a contract is worth.** It proves pairs of queries with and without the contract and lists the verdicts that change.
- `kumosql contracts-admit --nonempty TABLE` lists contracts that contradict each other, and `--fail-on conflicts` sets exit status 3.
