### New

- **`verify --head-compiled`.** `verify` can now take the compiled graph of the head as well as
  the base's (`--compiled`), and compares each side as its graph compiles it, so a change inside
  an include file is checked on the SQL it produces. With one graph only, what the other side
  leaves unevaluated stays unknown. In Python, `verify(..., head_compiled=)`.
