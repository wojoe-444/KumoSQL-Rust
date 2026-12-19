/- Generated with --writes from crates/kumosql-prover/src/statement_premises.rs. Do not edit. -/
namespace RustWrites

/-- An object name, as the list of its `ObjectName::parts()`. -/
abbrev Name := List String

/-- `ObjectType`. -/
inductive Obj where
  | table | externalTable | snapshotTable | view | materializedView | schema | function | tableFunction | procedure | model
  deriving DecidableEq

/-- An `ALTER TABLE` action: `RenameTo` and its new name, or another action. -/
inductive Action where
  | renameTo (to : Name)
  | other

/-- A `SET` target: an identifier and its text, or another expression. -/
inductive Target where
  | identifier (value : String)
  | other

/-- `Statement`, with the fields `written` reads: the written object's name,
    the object type of a `DROP`, the actions of an `ALTER TABLE`, the targets
    of a `SET` and nested statements (a `ConditionalBlock` as its body). -/
inductive Stmt where
  | query
  | createTable (name : Name)
  | createView (name : Name)
  | createFunction
  | createTableFunction
  | createProcedure
  | createSchema
  | insert (name : Name)
  | update (name : Name)
  | delete (name : Name)
  | merge (name : Name)
  | drop (objectType : Obj) (name : Name)
  | alterTable (name : Name) (actions : List Action)
  | truncate (name : Name)
  | declare
  | set (targets : List Target)
  | beginEnd (body : List Stmt) (exception : Option (List Stmt))
  | ifThen (branches : List (List Stmt)) (elseBranch : Option (List Stmt))
  | caseWhen (branches : List (List Stmt)) (elseBranch : Option (List Stmt))
  | loop (body : List Stmt)
  | whileDo (body : List Stmt)
  | forIn (body : List Stmt)
  | repeatUntil (body : List Stmt)
  | control
  | returns
  | raise
  | call
  | executeImmediate
  | assert
  | transaction
  | exportData
  | loadData (name : Name)
  | raw

/-- `Writes`: base names (lower-cased) whose rows may change, base names that
    may be created, replaced, altered or dropped, and whether anything may be
    written. A `BTreeSet` is read through membership. -/
structure WSet where
  rows : List String := []
  schema : List String := []
  all : Bool := false

/-- `Writes::extend`. -/
def WSet.extend (w v : WSet) : WSet := ⟨w.rows ++ v.rows, w.schema ++ v.schema, w.all || v.all⟩

/-- `Writes::is_empty`. -/
def WSet.isEmpty (w : WSet) : Bool := !w.all && w.rows.isEmpty && w.schema.isEmpty

/-- `Writes::all`. -/
def WSet.every : WSet := { all := true }

section
-- `lower` is `str::to_lowercase`.
variable (lower : String → String)

/-- `ObjectName::base_name`. -/
def baseName (n : Name) : String := n.getLast?.getD ""

/-- `base`. -/
def base (n : Name) : String := lower (baseName n)

/-- `base_of_key`: the last `.`-separated segment, lower-cased. -/
def baseOfKey (key : String) : String := lower ((key.splitOn ".").getLast?.getD key)

/-- `Writes::rows`. -/
def WSet.ofRows (n : Name) : WSet := { rows := [base lower n] }

/-- `Writes::schema`. -/
def WSet.ofSchema (n : Name) : WSet := { schema := [base lower n] }

/-- `ObjectType::is_relation`. -/
def isRelation (o : Obj) : Bool := [.table, .externalTable, .snapshotTable, .view, .materializedView].contains o

/-- The `SET` guard: every target is an identifier not starting with `@`. -/
def plainVariable : Target → Bool
  | .identifier v => !v.startsWith "@"
  | .other => false

/-- The `RenameTo` loop of the `ALTER TABLE` arm. -/
def renames : List Action → WSet
  | [] => {}
  | .renameTo t :: as => (WSet.ofSchema lower t).extend (renames as)
  | .other :: as => renames as

mutual
/-- `written`. -/
def written : Stmt → WSet
  | .query => {}
  | .createTable name => WSet.ofSchema lower name
  | .createView name => WSet.ofSchema lower name
  | .createFunction => {}
  | .createTableFunction => {}
  | .createProcedure => {}
  | .createSchema => {}
  | .insert name => WSet.ofRows lower name
  | .update name => WSet.ofRows lower name
  | .delete name => WSet.ofRows lower name
  | .merge name => WSet.ofRows lower name
  | .drop objectType name => if (objectType == .schema) then WSet.every else if isRelation objectType then WSet.ofSchema lower name else {}
  | .alterTable name actions => (WSet.ofSchema lower name).extend (renames lower actions)
  | .truncate name => WSet.ofRows lower name
  | .declare => {}
  | .set targets => if targets.all plainVariable then {} else WSet.every
  | .beginEnd body exception => (writtenIn body).extend (writtenOpt exception)
  | .ifThen branches elseBranch => (writtenOpt elseBranch).extend (writtenBranches branches)
  | .caseWhen branches elseBranch => (writtenOpt elseBranch).extend (writtenBranches branches)
  | .loop body => writtenIn body
  | .whileDo body => writtenIn body
  | .forIn body => writtenIn body
  | .repeatUntil body => writtenIn body
  | .control => {}
  | .returns => {}
  | .raise => {}
  | .call => WSet.every
  | .executeImmediate => WSet.every
  | .assert => {}
  | .transaction => {}
  | .exportData => {}
  | .loadData name => WSet.ofSchema lower name
  | .raw => WSet.every
/-- `written_in`: the union of the statements' writes. -/
def writtenIn : List Stmt → WSet
  | [] => {}
  | s :: ss => (written s).extend (writtenIn ss)
/-- `written_in(x.as_deref().unwrap_or_default())`. -/
def writtenOpt : Option (List Stmt) → WSet
  | none => {}
  | some ss => writtenIn ss
/-- The branch loop of the `IF` and `CASE` arm. -/
def writtenBranches : List (List Stmt) → WSet
  | [] => {}
  | b :: bs => (writtenIn b).extend (writtenBranches bs)
end

/-- `ForeignKey`. -/
structure FK where
  columns : List String
  parent : String
  parentColumns : List String

/-- `TableSchema`. `facts` holds `not_null`, `unique_keys`,
    `scoped_unique_keys`, `functional_dependencies`, `row_conditions`,
    `not_nan`, `defaults` and `kind`, which `restrict` keeps or clears
    together. -/
structure Table (Φ : Type) where
  columns : List String := []
  types : List (String × String) := []
  facts : List Φ := []
  foreignKeys : List FK := []

/-- `ProverSchema`: its tables in order, by key. -/
abbrev Schema (Φ : Type) := List (String × Table Φ)

-- A source that drops the call to `normalize_table_key` still translates.
set_option linter.unusedVariables false in
/-- `restrict`. `normalize` is `normalize_table_key`. -/
def restrict {Φ : Type} (normalize : String → String) (schema : Schema Φ) (writes : WSet) :
    Schema Φ :=
  if writes.all then [] else
  if writes.isEmpty then schema else
  let touched := fun (key : String) => let b := baseOfKey lower key; ((writes.rows.contains b) || (writes.schema.contains b))
  schema.filterMap fun (key, table) =>
    let b := baseOfKey lower key
    if (writes.schema.contains b) then none else
    let kept : Table Φ := if (writes.rows.contains b) then { columns := table.columns, types := table.types } else table
    some (key, { kept with foreignKeys := kept.foreignKeys.filter fun fk => (!(touched (normalize fk.parent))) })

end

end RustWrites
