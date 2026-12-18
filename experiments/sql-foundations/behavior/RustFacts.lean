/- Generated with --facts from crates/kumosql-prover/src/canonical.rs and crates/kumosql-prover/src/smt.rs. Do not edit. -/
namespace RustFacts

/-- `JoinKind`. -/
inductive Kind where
  | inner | left | right | full | cross
  deriving DecidableEq

/-- A `TableFactor`: a base table, an `UNNEST` with its alias and `WITH
    OFFSET` alias, a parenthesized join (`NestedJoin`, a `TableWithJoins` as
    its relation and its joins, each with its kind) or another item
    (`Derived`, `TableFunction`, `Pivot`, `Unpivot`, `MatchRecognize`,
    `Align`), each with its alias. -/
inductive Factor where
  | table (alias : Option String)
  | unnest (alias : Option String) (offset : Option (Option String))
  | nested (relation : Factor) (joins : List (Kind × Factor)) (alias : Option String)
  | other (alias : Option String)

/-- A `TableWithJoins` of a `FROM` clause. -/
structure Twj where
  relation : Factor
  joins : List (Kind × Factor)

mutual
/-- `factor_aliases`. -/
def Factor.aliases : Factor → List String
  | .unnest alias offset => alias.toList ++ (offset.bind id).toList
  | .nested relation joins _ => relation.aliases ++ joinAliases joins
  | .table alias => alias.toList
  | .other alias => alias.toList
/-- The loop of the `NestedJoin` arm of `factor_aliases`. -/
def joinAliases : List (Kind × Factor) → List String
  | [] => []
  | (_, f) :: js => f.aliases ++ joinAliases js
end

/-- `select_aliases`. -/
def selectAliases (items : List Twj) : List String :=
  items.flatMap fun t => t.relation.aliases ++ joinAliases t.joins

set_option linter.unusedVariables false in
/-- The join-kind match of `null_supplied_twj`: what a join adds to the
    NULL-supplied aliases, from the aliases to its left and its own. -/
def supplied (k : Kind) (left right : List String) : List String :=
  match k with
  | .inner => []
  | .left => right
  | .right => left
  | .full => left ++ right
  | .cross => []

mutual
/-- `null_supplied_nested`, and `null_supplied_inside` of a factor: for a
    parenthesized join, `null_supplied_twj` of its `TableWithJoins`. -/
def nestedSupplied : Factor → List String
  | .nested relation joins _ => nestedSupplied relation ++ joinsSupplied relation.aliases joins
  | _ => []
/-- The loop of `null_supplied_twj`, with `left` the aliases so far. -/
def joinsSupplied : List String → List (Kind × Factor) → List String
  | _, [] => []
  | left, (k, f) :: js =>
    nestedSupplied f ++ supplied k left f.aliases ++ joinsSupplied (left ++ f.aliases) js
end

/-- `null_supplied_twj`. -/
def twjSupplied (relation : Factor) (joins : List (Kind × Factor)) : List String :=
  nestedSupplied relation ++ joinsSupplied relation.aliases joins

/-- `null_supplied`. -/
def nullSupplied (items : List Twj) : List String :=
  items.flatMap fun t => twjSupplied t.relation t.joins

set_option linter.unusedVariables false in
/-- The join-kind match of the ON slots of `slots_select`. -/
def extendedBy (k : Kind) (seen right : List String) : List String :=
  match k with
  | .inner => []
  | .left => right
  | .right => seen
  | .full => seen ++ right
  | .cross => []

set_option linter.unusedVariables false in
/-- The ON-slot loop of `slots_select` over one `TableWithJoins`: the
    `visible` aliases of each join, in order. -/
def onLoop : List String → List String → List (Kind × Factor) → List (List String)
  | _, _, [] => []
  | seen, extended, (k, f) :: js =>
    let right := f.aliases
    let extended := extended ++ nestedSupplied f
    let visible := (seen ++ right).filter fun a => (!(extended.contains a))
    visible :: onLoop (seen ++ right) (extended ++ extendedBy k seen right) js

/-- The facts `facts_for` supplies: NOT NULL, integer and exact terms, each
    an alias and a column. -/
structure Facts where
  notNull : List (String × String)
  integer : List (String × String)
  exact : List (String × String)

/-- The arms of the declared-type match of `facts_for` that insert an
    integer term. -/
def integerType : Option String → Bool
  | some "INT64" => true
  | some "NUMERIC" => false
  | some "BIGNUMERIC" => false
  | _ => false

/-- The arms that insert an exact term. -/
def exactType : Option String → Bool
  | some "INT64" => true
  | some "NUMERIC" => true
  | some "BIGNUMERIC" => true
  | _ => false

section
variable {T : Type} (keyOf : String → Option String) (tableOf : String → Option T)
  (columns : T → List String) (isNotNull : T → String → Bool) (baseType : T → String → Option String)

/-- The columns `facts_for` reads for each alias: the alias, its table and
    each column of the table. -/
def entries (here : List String) : List (String × T × String) :=
  here.flatMap fun alias =>
    match keyOf alias with
    | none => []
    | some key =>
      match tableOf key with
      | none => []
      | some table => (columns table).map fun c => (alias, table, c)

set_option linter.unusedVariables false in
/-- `facts_for`. -/
def factsFor (here nullable : List String) : Facts where
  notNull := (entries keyOf tableOf columns here).filterMap fun (alias, table, c) =>
    if ((!(nullable.contains alias)) && (isNotNull table c)) then some (alias, c) else none
  integer := (entries keyOf tableOf columns here).filterMap fun (alias, table, c) =>
    if integerType (baseType table c) then some (alias, c) else none
  exact := (entries keyOf tableOf columns here).filterMap fun (alias, table, c) =>
    if exactType (baseType table c) then some (alias, c) else none

set_option linter.unusedVariables false in
/-- The facts of the WHERE slot of a `SELECT`. -/
def whereFacts (items : List Twj) : Facts :=
  let nullable : List String := nullSupplied items
  factsFor keyOf tableOf columns isNotNull baseType (selectAliases items) nullable

set_option linter.unusedVariables false in
/-- The facts of the ON slot of each join of a `TableWithJoins`, with the
    `SELECT`'s NULL-supplied aliases. -/
def onFacts (items : List Twj) (t : Twj) : List Facts :=
  let nullable : List String := nullSupplied items
  (onLoop t.relation.aliases (nestedSupplied t.relation) t.joins).map fun visible =>
    factsFor keyOf tableOf columns isNotNull baseType visible []
end

end RustFacts
