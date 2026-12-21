### Fixed

- **`serve --equivalence` gives a check when some run does not compile.** `check_sql` then counts the rows of the compiled runs that the target lacks, and the reason says how many runs compiled. When none did, the reason says how to settle it.
