### New

- **Options that only the library had.** More commands now take the settings their engines already read:
  - `overlap` and `rollups` compare with part of a project: `--select`, `--tag`, `--folder`, and `--role` and `--sizes` for table roles. `table-profile` takes `--sizes` too.
  - `minimize` leaves things alone when told to: `--pin`, `--keep-column`, `--check`, `--exclude-move`. It also takes `--max-attempts` and the move weights of `reduce`, and its report lists the id of each move in `move_details`.
  - `shared-models` takes `--admit`, `--similarity` and `--conditions`, which says what an unproven near duplicate would need.
  - `reconcile-sql` takes `--map` for columns with different names and `--rules` for differences you can explain.
  - `metric-diff` takes `--not-null`, `--integer` and `--exact` for what you know about a source column.
  - `metric-proof` takes `--timeout-seconds`, and `advisor` takes `--min-readers` and `--max-per-kind`.
