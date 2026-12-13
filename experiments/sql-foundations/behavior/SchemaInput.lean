import RegistryInput

namespace BoundSchema

/-- The declared tables, in iteration order, after SQL or SQLX binding.
    Only fields inspected by Registry::new are projected here. -/
structure Scoped where
  columns : List String
  scope : List String
  sqlEquality : Bool

structure Foreign where
  columns : List String
  parent : String
  parentColumns : List String

structure Table where
  name : String
  columns : List String := []
  types : List (String × String) := []
  notNull : List String := []
  notNan : List String := []
  keys : List (List String) := []
  scopedKeys : List Scoped := []
  foreignKeys : List Foreign := []

abbrev Catalog := List Table

/-- Rust char::is_whitespace uses Unicode White_Space. -/
def space (c : Char) : Bool :=
  let n := c.toNat
  (9 ≤ n && n ≤ 13) || (8192 ≤ n && n ≤ 8202) ||
    [32, 133, 160, 5760, 8232, 8233, 8239, 8287, 12288].contains n

def trim (cs : List Char) := ((cs.dropWhile space).reverse.dropWhile space).reverse

def upper (s : String) := String.mk ((trim s.toList).map Char.toUpper)

def headName (s : String) :=
  String.mk (trim (s.toList.takeWhile (· != '(')))

structure Parts where
  done : List String := []
  part : String := ""
  quoted : Bool := false

def Parts.flush (p : Parts) : Parts :=
  if p.part.isEmpty then p else {p with done := p.done ++ [p.part], part := ""}

end BoundSchema
