/- Inputs to the development projection of the FLOAT64 admission guard.
   Scalar groups the explicitly enumerated non-floating SQL types.
   Unknown also includes user-defined names. -/
namespace FloatGuard

inductive Ty where
  | scalar | floating | unknown
  | array (element : Ty)
  | range (element : Ty)
  | record (fields : List Ty)

inductive Event where
  | table | derived | join | otherFactor
  | floating | parameter | division | otherBinary
  | cast (target : Ty)
  | rangeLiteral (element : Ty)
  | array (element : Ty)
  | record (fields : List Ty)
  | call (name : String)
  | otherExpr

/-- Each table lookup may fail. Even a found table can lack a column
    list or a declared base type for one of its columns. -/
structure Trace where
  tables : List (Option (List (Option String)))
  visits : List Event

end FloatGuard
