import SqlxInput

/- Generated from kumosql-prover/src/sqlx.rs with --sqlx. -/
namespace RustSqlx

def interpolated (i : Prepared) := (!i.names.isEmpty)

def staticQuery (i : Prepared) := (((interpolated i) && (!i.dynamic)) && i.blocks.isEmpty)

def pair (l r : Prepared) : Bool :=
  if (l.blocks != r.blocks) then false else
  if ((l.dynamic || r.dynamic) && (l.source != r.source)) then false else
  if (l.names != r.names) then false else true

def bindings {α : Type} (tables : Catalog α) (targets : Entries) : Catalog α :=
  targets.foldl (fun out (key, target) =>
    match tables target with
    | none => out
    | some columns =>
        if (!(tables key).isSome) then
          fun k => if k = key then some columns else out k
        else out) tables

def restore (names : Entries) (input : String) : String :=
  names.foldl (fun text (key, original) =>
    ((text.replace (quoted key) original).replace key original)) input

end RustSqlx
