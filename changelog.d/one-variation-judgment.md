### Changed

- **One judgment for results that can vary.** Join-order rewrites, model reuse and shared-logic proposals now refuse the same classes of SQL as the refactor checks (order-dependent and approximate aggregates, ties, `TABLESAMPLE`, system variables), so some of them now decline where they offered a result before.
