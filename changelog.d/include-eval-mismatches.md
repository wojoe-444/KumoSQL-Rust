### Fixed

- Include helpers could be given text that JavaScript would not give: `1 | 2` read as `1`, a
  top-level `T.n = "b"` ignored, a closure or a copy keeping a value that changes later, exports
  that `module.exports = {...}` replaces still read, and `.length`, key order, string comparison,
  `trim`, template line endings and the third argument of `map` unlike JavaScript's. Each is now
  computed as JavaScript does or left unevaluated.
