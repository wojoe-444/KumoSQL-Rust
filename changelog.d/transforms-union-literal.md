### Fixed

- **`transforms` no longer calls a mixed union column a literal.** A column that is a constant in one branch of a set operation and reads an input column in another is now a `derived_expression`. Before, it was a `literal` although it listed that input column as a source. A column that is a constant in every branch is still a `literal`.
