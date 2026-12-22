### Fixed

- **`semantic-parity` gives a check for star specifications it cannot read.** An `unknown` report for a valid star now carries `reconciliation_sql`: the star joined on its declared keys against the legacy query, on the columns both output, with the columns left out named in `unknown`.
