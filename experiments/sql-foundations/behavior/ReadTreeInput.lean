import ReadProof

namespace ReadTree
open PhysicalRead

/-- Ordinary syntax groups preserve child order. A WITH block pairs
    each name with its own definition. Function callbacks have no path. -/
inductive Tree where
  | leaf (table : Option (List String))
  | seq (items : List Tree)
  | scope (recursive : Bool) (defs : List (String × Tree)) (body : Tree)

/-- Lists allow empty and optional fields as well as repeated children. -/
inductive Fields where
  | query (body orders lim pipes : List Tree)
  | assertion (condition payload : List Tree)
  | order (key collation : List Tree)
  | limit (count offset : List Tree)
  | star (qualifier replace : List Tree)
  | grouping (nested : List Tree)
  | window (parts order starts ends : List Tree)
  | pivot (aggregates key values : List Tree)
  | unpivot (keys : List Tree)
  | select (items sources filters groups windows : List Tree)
  | table (times sample callback : List Tree)
  | call (having args order limit over : List Tree)
  | extract (part value zone : List Tree)

def under (frame : Frame) (v : Visit) : Visit :=
  { v with frames := frame :: v.frames }

end ReadTree
