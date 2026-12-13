namespace ClosedKeys

abbrev Text := List Char

def join (sep : Char) (encode : α → Text) : List α → Text
  | [] => []
  | x :: xs => encode x ++ if xs.isEmpty then [] else sep :: join sep encode xs

inductive Cell where
  | null
  | bool (b : Bool)
  | int (i : Int)
  | str (s : String)
  deriving DecidableEq

structure Codec where
  decimal : Int → Text
  debug : String → Text

inductive Ty where
  | int | bool | str | null
  deriving DecidableEq

abbrev Row := List Cell

/-- Input after inference and evaluation have both returned. A missing
    observation in the comparison represents failure of either stage. -/
structure Observation where
  inferred : List Ty
  names : List String
  rows : List Row

end ClosedKeys
