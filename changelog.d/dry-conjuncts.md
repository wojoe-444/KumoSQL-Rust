### Fixed

- **Partition checks read parenthesized filters.** A filter written in parentheses, such as `WHERE (region = EU)`, is now recognized and reported as a filter on another column.
