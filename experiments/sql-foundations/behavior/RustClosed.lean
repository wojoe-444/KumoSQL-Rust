import ClosedInput

/- Generated with --closed. The Cell domain includes exactly the four
   value constructors expected for closed queries. HashMap lookup uses
   zero for an absent key and equality checks the combined support. -/
namespace ClosedKeys

def group (c : Codec) : Cell → Text
  | .null => ['N']
  | .bool b => 'B' :: (if b then "true".toList else "false".toList)
  | .int i => '#' :: c.decimal i
  | .str s => 'S' :: c.debug s

def key (c : Codec) := join (Char.ofNat 31) (group c)

def lookup (keys : List Text) (k : Text) (start : Nat) : Nat :=
  keys.foldl (fun n x => if x == k then n + 1 else n) start

def mapEq (xs ys : List Text) : Bool :=
  (xs ++ ys).all fun k => lookup xs k 0 == lookup ys k 0

def sameBag (c : Codec) (a b : Observation) : Bool :=
  if a.names.length != b.names.length then false
  else mapEq (a.rows.map (key c)) (b.rows.map (key c))

def finalized : Ty → Ty
  | .null => .int
  | t => t

def tag : Cell → Option Ty
  | .null => none
  | .bool _ => some .bool
  | .int _ => some .int
  | .str _ => some .str

/-- A sorted, deduplicated list of non-null type names is represented
    by its three membership bits, in BOOL, INT64, STRING order. -/
def kinds (a : Observation) :=
  (List.range a.names.length).map fun i =>
    [Ty.bool, Ty.int, Ty.str].map fun t =>
      a.rows.any fun r => (r[i]?.bind tag) == some t

def accepts (c : Codec) (names : Bool) (a b : Observation) : Bool :=
  if a.inferred.map finalized != b.inferred.map finalized then false
  else if (names && a.names != b.names) || !sameBag c a b then false
  else if !a.rows.isEmpty && kinds a != kinds b then false
  else true

def prove (c : Codec) (names : Bool) (left right : Option Observation) : Option Nat := do
  let a ← left
  let b ← right
  if accepts c names a b then some a.rows.length else none

end ClosedKeys
