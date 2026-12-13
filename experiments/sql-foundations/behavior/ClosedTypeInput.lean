import ClosedInput

namespace ClosedTypes
open ClosedKeys

/-- Names are supplied after Rust lowercasing. Duplicate occurrences matter. -/
structure Source where
  qualifier : Option String
  columns : List (String × Ty)

inductive MathOp where | add | sub | mul
inductive LogicOp where | conj | disj
inductive RelOp where | eq | ne | lt | le | gt | ge

inductive Binary where
  | math (op : MathOp)
  | logic (op : LogicOp)
  | rel (op : RelOp)
  | other

/-- Project decoded literal payloads and normalized identifier parts.
    Unsupported AST nodes (including other literals) become reject. -/
inductive Term where
  | lit (v : Cell)
  | col (parts : List String)
  | nested (e : Term)
  | minus (e : Term)
  | neg (e : Term)
  | isNull (e : Term) (negated : Bool)
  | binary (l : Term) (op : Binary) (r : Term)
  | reject

end ClosedTypes
