### Fixed

- `verify`, `change-report` and `ci-check` no longer say `unchanged` or `proven` for an action
  that holds a `${...}` expression KumoSQL did not evaluate (an include helper it cannot read, a
  `js` block value, a project variable, a computed config value), or for anything that reads it,
  unless the two states are byte for byte the same files. An edit made only inside an include
  file used to go unnoticed.
- `reduce` and `plan-refactor` no longer remove or rewrite anything when some action holds such
  an expression, because it may read any table. A `ref()` written only inside a helper could
  delete a live table. The report names the expression; a compiled graph (`--compiled`) lets
  them work again.
