### Fixed

- **Long dependency chains no longer overflow the stack.** `check-malloy` and `reduce` found cycles with their own recursive searches; every command now uses the one iterative cycle finder.
