### Changed

- **Development tooling and PR workflow.** Added host-level build acceleration documentation and setup scripts (`docs/dev-speed.md`, `scripts/setup-dev-speed.ps1`, `scripts/setup-dev-speed.sh`), moved `proof-ledger.yml` off `pull_request` triggers onto `main`/schedule/manual runs, and introduced `changelog.d/` fragments with `scripts/assemble-changelog.py` to prevent `CHANGELOG.md` merge conflicts across concurrent PRs.
