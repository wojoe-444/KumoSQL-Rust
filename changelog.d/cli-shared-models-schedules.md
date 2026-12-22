### New

- **`shared-models --workflows FILE`** reads the production schedules of a Dataform project. A shared model whose readers run at different times is now advised as a view.

### Fixed

- **`capabilities` lists every kind of input.** 25 commands left out inputs that they accept, such as the compiled graph of `overlap` or the contracts of `reduce`. Table sizes and convention files now have ids of their own.
