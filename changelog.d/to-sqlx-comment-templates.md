### Fixed

- **`to-sqlx` accepts `${` in SQL comments.** A comment that holds `${` no longer fails the conversion. It is written `$ {` in the SQLX, with a warning, so Dataform does not read it as an interpolation. When SQL is refused, the `to-sqlx` error now says why, without quoting the SQL.
