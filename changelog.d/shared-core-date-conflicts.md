### Fixed

- `kumosql shared-core` lists dates cut from different columns, such as `DATE(planned_ts)` and `DATE(arrived_ts)` under one name, as competing definitions in `conflicts`. One column cut to different periods is still only a different grain.
