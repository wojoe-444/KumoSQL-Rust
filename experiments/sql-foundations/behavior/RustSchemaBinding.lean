import SchemaInput
import SqlxInput

/- Generated from Input::bindings, Input::schema and the static arm of
   assess with --schema-binding. IndexMap keys are distinct. -/
namespace BoundSchema

def view (db : Catalog) : RustSqlx.Catalog Table :=
  fun k => (db.find? (fun t => t.name == k)).map (fun t => {t with name := ""})

def bindLoop (db : Catalog) (ts : RustSqlx.Entries) (start : Option Catalog) :=
  let tables := view db
  ts.foldl (fun out (key, target) =>
    match tables target with
    | none => out
    | some columns =>
        if (!(tables key).isSome) then
          some (out.getD db ++ [{columns with name := key}])
        else out) start

def assessment (schema : Option Catalog) (l : RustSqlx.Prepared) :=
  let bound := schema.bind fun db => bindLoop db l.targets none
  bound.or schema

end BoundSchema
