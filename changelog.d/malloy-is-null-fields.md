### Fixed

- **Malloy null tests stay inside their field.** `pick 1 when score is not null else 0` no longer truncates the dimension and invents a field called `score`: every Malloy reader now shares one rule for where a field starts, and a `dimension:` or `measure:` entry without a name is reported instead of dropped.
