import ArrayAccess

/- ARRAY_TO_STRING operates on STRING or BYTES after coercion. For
   strings the units are UTF-8 bytes. An omitted null_text removes
   NULL items, whereas an empty replacement retains a field. -/
namespace ArrayText
open ConditionalEval ArrayAccess

abbrev Bytes := List Nat

def parts (replacement : Option Bytes) (xs : List (Option Bytes)) : List Bytes :=
  xs.filterMap (fun x => x.orElse fun _ => replacement)

theorem omitted (xs : List (Option Bytes)) : parts none xs = xs.filterMap id := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    cases x <;> simp_all [parts, Option.orElse]

theorem supplied (xs : List (Option Bytes)) (replacement : Bytes) :
    parts (some replacement) xs = xs.map (fun x => x.getD replacement) := by
  induction xs with
  | nil => rfl
  | cons x xs ih => cases x <;> simp_all [parts, Option.orElse]

def joinFrom (sep : Bytes) (seen : Bool) : List Bytes → Bytes
  | [] => []
  | x :: xs => (if seen then sep else []) ++ x ++ joinFrom sep true xs

theorem join_length (sep : Bytes) (seen : Bool) (xs : List Bytes) :
    (joinFrom sep seen xs).length =
      (xs.map List.length).sum + (xs.length - (if seen then 0 else 1)) * sep.length := by
  induction xs generalizing seen with
  | nil => simp [joinFrom]
  | cons x xs ih =>
    cases seen <;> simp [joinFrom, ih, Nat.add_mul] <;> omega

theorem join_append (sep : Bytes) (xs ys : List Bytes) (seen : Bool) :
    joinFrom sep seen (xs ++ ys) =
      joinFrom sep seen xs ++ joinFrom sep (seen || !xs.isEmpty) ys := by
  induction xs generalizing seen with
  | nil => simp [joinFrom]
  | cons x xs ih => simp [joinFrom, ih, List.append_assoc]

def render (xs : SqlArray Bytes) (sep : Option Bytes)
    (replacement : Option (Option Bytes)) : Result Bytes :=
  match xs, sep, replacement with
  | none, _, _ | _, none, _ => .null
  | _, _, some none => .fail .unsupported
  | some items, some d, r => .val (joinFrom d false (parts r.join items))

def observe (xs : SqlArray Bytes) (sep r : Bytes) : List (Result Bytes) :=
  [render xs (some sep) none, render xs (some sep) (some (some [])),
   render xs (some sep) (some (some r)), render xs (some sep) (some none),
   render xs none (some (some r))]

#print axioms omitted
#print axioms supplied
#print axioms join_length
#print axioms join_append
end ArrayText
