### Fixed

- **A query that computes an `INTERVAL` can fail.** `INTERVAL a YEAR` is out of range for a large
  `a`, but two of the prover's three checks took it for an expression that never raises an error, so
  a proof could drop its runtime-error caveat. Both now share one rule.
