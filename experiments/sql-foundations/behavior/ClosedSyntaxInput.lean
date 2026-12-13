import ClosedLayoutProof
import FilterProof

namespace ClosedSyntax
open ClosedKeys ClosedTypes ClosedUnion

/-- Identifier spelling before folding. The traversal fragment includes
    calls rejected by closed admission. For calls the lists encode expression
    arguments, optional HAVING, ORDER BY, optional LIMIT and window keys.
    A subquery payload belongs to another level. -/
inductive Expr where
  | lit (v : Cell)
  | ident (n : String)
  | path (parts : List String)
  | field (e : Expr) (n : String)
  | nested (e : Expr)
  | minus (e : Expr)
  | neg (e : Expr)
  | isNull (e : Expr) (b : Bool)
  | binary (l : Expr) (op : Binary) (r : Expr)
  | call (c : FilterRule.Call) (args having order limit partitions windowOrder : List Expr)
  | sub (body : Expr)
  | inQuery (e body : Expr)

inductive Output where
  | expr (alias : Option String) (e : Expr)
  | star

mutual
  inductive Query where
    | select (m : Modifiers) (items : List Output) (w : Option Expr) (inputs : Sources)
    | query (h : Header) (body : Query)
    | union (all mode corresponding : Bool) (l r : Query)
  inductive Sources where
    | nil
    | cons (alias : Option String) (q : Query) (rest : Sources)
end

end ClosedSyntax
