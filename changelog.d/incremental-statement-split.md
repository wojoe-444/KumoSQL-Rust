### Fixed

- **Incremental scripts split correctly.** A `;` inside a `/* */` comment or a triple-quoted string no longer cuts an incremental model's operations in two, and a quote inside a comment no longer hides the statement after it (a `GRANT` could swallow a following `DELETE` and pass as harmless).
