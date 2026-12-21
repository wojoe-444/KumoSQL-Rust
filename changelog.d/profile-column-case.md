### Fixed

- **Table profiles read column names case-insensitively.** A model column aliased in one case (`x AS TS`) and read downstream in another (`DATE(ts)`) is now traced instead of reported as `unknown_column`. Reported output names keep their spelling.
