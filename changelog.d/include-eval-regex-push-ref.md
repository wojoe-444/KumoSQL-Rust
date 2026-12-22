### New

- **More include helpers are evaluated without a compiled graph.** `replace` and `replaceAll`
  with a regular expression, `push` onto an array the same function declares, and `ref` passed to a helper
  (each call is recorded as a dependency). Anything whose result could differ from JavaScript is
  still refused.

### Fixed

- Include helpers wrote large and small numbers unlike JavaScript (`1e21`), read `1e3`, `0x1F`
  and `010` at a module's top level as `1`, `0` and `10`, and returned a text `replace`
  replacement such as `$&` literally.
