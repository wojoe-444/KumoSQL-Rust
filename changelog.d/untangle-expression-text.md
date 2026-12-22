### Changed

- **`untangle` shows the repeated expression.** A `repeated_expression` finding names the expression itself instead of only its hash (new `hash` and `expression` fields), and lists in `computed_by` the table columns that already compute it from the same columns.
