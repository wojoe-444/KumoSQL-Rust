### Fixed

- **`metric-proof` of a column with itself is `equivalent`.** Naming the same column of the same model on both sides returned `unknown` when the model's grain was unknown. A missing model or column is still an input error.
