import ClosedProjection

namespace ClosedUnion
open ClosedTypes

/-- Presence of individual query clauses before any admission decision. -/
structure Header where
  withClause : Bool := false
  pipes : Bool := false
  orderBy : Bool := false
  limit : Bool := false

structure Modifiers where
  distinct : Bool := false
  selectAs : Bool := false
  groupBy : Bool := false
  having : Bool := false
  qualify : Bool := false
  window : Bool := false

/-- Named expression lists without FROM. Other SELECT shapes, pipe
    bodies and non-UNION operations are outside this checker. -/
inductive Tree where
  | select (mods : Modifiers) (es : Projection) (predicate : Option Term)
  | query (h : Header) (body : Tree)
  | union (all mode corresponding : Bool) (l r : Tree)
  | reject

end ClosedUnion
