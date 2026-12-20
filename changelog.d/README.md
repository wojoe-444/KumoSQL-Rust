# Changelog fragments

Add one Markdown file here per user-visible change instead of editing `CHANGELOG.md` directly in feature pull requests. That avoids merge conflicts when several PRs land in parallel.

## Format

Create a file named `changelog.d/<short-slug>.md` (for example `changelog.d/682-dev-speed.md` or `changelog.d/rewrite-incremental.md`) containing one category heading followed by one or more bullet entries:

```markdown
### New

- **Short bold title.** Concise description of the user-visible change.
```

Valid headings match `CHANGELOG.md`:

- `### New`
- `### Changed`
- `### Fixed`
- `### Removed`
- `### Deprecated`
- `### Security`

A single PR may include more than one heading in its fragment file.

## Validation and release assembly

Check fragments locally (also run in CI):

```sh
python3 scripts/assemble-changelog.py --check
```

Fold all fragments into `CHANGELOG.md` under `## Unreleased` (or a release version heading) and remove the consumed fragment files:

```sh
python3 scripts/assemble-changelog.py --unreleased
# or at release time:
python3 scripts/assemble-changelog.py --release 0.4.3
```
