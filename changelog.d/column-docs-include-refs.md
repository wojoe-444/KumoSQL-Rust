### Fixed

- **`column-docs` no longer drops descriptions taken from `includes/`.** A column value that is a plain reference such as `docs.order_id` is now read through the include evaluator. A value that is not read, such as a whole `columns: docs.orders` block, a call or a concatenation, is listed under `unread`. Before, both were left out and `unread` was empty.
