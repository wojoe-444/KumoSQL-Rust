import ReadTreeProof

namespace Substitution
open RustSqlx

abbrev Text := List Nat

def units (s : String) : Text := s.toList.map Char.toNat

/-- Strict argument parsing either fails, yields a self call, one
    object, or positional arguments. A missing string denotes a
    non-string value. Keys in a decoded object are unique. -/
inductive Arguments where
  | invalid
  | selfRef
  | positional (args : List (Option String))
  | object (fields : List (String × Option String))

structure State where
  sql : Text
  bound : List (String × Nat)

abbrev Parser := Text → ReadTree.Parsed

end Substitution
