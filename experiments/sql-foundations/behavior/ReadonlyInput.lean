/- Statement events are the ordered calls to visit_statement for a parsed
   root. Query shape erases expressions and folds CTEs into a conjunction. -/
namespace RustReadonly

inductive Shape where
  | select | fromTable
  | subquery (q : Shape)
  | combine (l r : Shape)
  | withCte (body cte : Shape)

inductive Tag where
  | query | other
  deriving DecidableEq

inductive Root where
  | query (shape : Shape) (events : List Tag)
  | other

inductive Kind where
  | word | quoted | str | number | symbol
  deriving DecidableEq

structure Token where
  kind : Kind
  text : String
  deriving DecidableEq

abbrev Tokens := List Token

end RustReadonly
