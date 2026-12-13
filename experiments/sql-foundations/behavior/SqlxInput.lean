/- Inputs after Input::new. Each BTreeMap is in key order. Block tags
   represent the section kinds. Name and target values are exact strings. -/
namespace RustSqlx

abbrev Entries := List (String × String)
abbrev Catalog (α : Type) := String → Option α

structure Prepared where
  source : String
  blocks : List (Nat × String)
  dynamic : Bool
  names : Entries
  targets : Entries

def quoted (k : String) := "`" ++ k ++ "`"

end RustSqlx
