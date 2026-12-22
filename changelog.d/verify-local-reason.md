### Fixed

- **`verify` reports the reason closest to the edit.** A proof is retried with the tables below the checked one expanded further; a failure now keeps the reason of the first, most local attempt instead of the last one, which could name a construct in an unchanged upstream table. A refusal by `--admit` is still reported first.
