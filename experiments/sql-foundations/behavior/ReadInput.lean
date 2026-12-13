import RustSqlx
import RustSchema

/- A callback trace after parsing. Each enclosing WITH provides its names
   and the index of the CTE being visited, or none for the query body.
   A table visit supplies ObjectName.parts(), a table function supplies
   none. A missing trace means parsing failed. -/
namespace PhysicalRead

structure Frame where
  names : List String
  recursive : Bool
  index : Option Nat

structure Visit where
  table : Option (List String)
  frames : List Frame := []

abbrev Trace := Option (List (List Visit))

end PhysicalRead
