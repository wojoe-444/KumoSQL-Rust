### New

- **`rewrite --admit`.** `rewrite` takes the assumption categories of `minimize --admit` (`universal`, `execution`, `data`).
- **Unadmitted rewrites are shown.** A change `rewrite` finds but cannot admit is reported under `unadmitted` with its SQL, the missing premises, the categories that would admit it and a check query. It is never returned as `sql`.
