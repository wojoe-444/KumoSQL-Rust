import JsGroup

namespace JsArguments
open JsGroup

/-- Each entry represents one non-trivia token. Commas in a string,
    template or regex live inside a single ordinary token. -/
inductive Item where
  | plain | comma | opening (k : Kind) | closing (k : Kind)
  deriving DecidableEq

abbrev Items := List Item
open Item

def token : Item → Token
  | opening k => .beginGroup k
  | closing k => .finish k
  | _ => .atom

/-- The current argument and all subsequent ones. A final comma
    does not start another argument unless another token follows. -/
def split (depth : Nat) (current : Items) : Items → List Items
  | [] => if current.isEmpty then [] else [current]
  | i :: xs =>
    match i with
    | comma => if depth = 0 then current :: split depth [] xs
               else split depth (current ++ [i]) xs
    | plain => split depth (current ++ [i]) xs
    | opening _ => split (depth+1) (current ++ [i]) xs
    | closing _ => split (depth-1) (current ++ [i]) xs

/-- Inside a group every comma is part of the current argument. -/
theorem nested (body : Items) (ok : Balanced (body.map token)) (depth : Nat)
    (cur tail : Items) :
    split (depth+1) cur (body ++ tail) = split (depth+1) (cur ++ body) tail := by
  generalize h : List.map token body = stream at ok
  induction ok generalizing body depth cur tail with
  | empty =>
    simp at h
    simp [h]
  | plain _ ih =>
    cases body with
    | nil => contradiction
    | cons i xs =>
      cases i <;> simp [token] at h
      all_goals
        rw [List.cons_append,split]
        simp [ih _ _ _ _ h]
  | pair k inner more ih ih' =>
    cases body with
    | nil => contradiction
    | cons i xs =>
      cases i <;> simp [token] at h
      obtain ⟨rfl,eq⟩ := h
      obtain ⟨l,r,rfl,hl,hr⟩ := List.map_eq_append_iff.mp eq
      cases r with
      | nil => contradiction
      | cons j ys =>
        cases j <;> simp [token] at hr
        obtain ⟨rfl,rest⟩ := hr
        rw [List.cons_append,List.append_assoc,split,ih _ _ _ _ hl,List.cons_append,split]
        simp [ih' _ _ _ _ rest]

/-- A top-level argument can contain arbitrarily nested balanced groups. -/
inductive Argument : Items → Prop where
  | empty : Argument []
  | value {xs} : Argument xs → Argument (plain :: xs)
  | nest (k : Kind) {body xs : Items} : Balanced (body.map token) → Argument xs →
      Argument (opening k :: (body ++ closing k :: xs))

theorem argument (xs : Items) (ok : Argument xs) (cur tail : Items) :
    split 0 cur (xs ++ tail) = split 0 (cur ++ xs) tail := by
  induction ok generalizing cur tail with
  | empty => simp
  | value _ ih => rw [List.cons_append,split,ih]; simp
  | nest k inner _ ih =>
    rw [List.cons_append,List.append_assoc,split,nested _ inner,List.cons_append,split,ih]
    simp

theorem at_comma (xs tail : Items) (ok : Argument xs) :
    split 0 [] (xs ++ comma :: tail) = xs :: split 0 [] tail := by
  rw [argument _ ok,split,if_pos rfl,List.nil_append]

theorem last (xs : Items) (ok : Argument xs) (present : xs ≠ []) :
    split 0 [] xs = [xs] := by
  simpa [split,present] using argument _ ok [] []

def joined : List Items → Items
  | [] => []
  | [x] => x
  | x :: y :: xs => x ++ comma :: joined (y :: xs)

theorem recover (args : List Items)
    (good : ∀ a ∈ args, Argument a ∧ a ≠ []) :
    split 0 [] (joined args) = args := by
  induction args with
  | nil => rfl
  | cons x xs ih =>
    have first := good x (.head _)
    cases xs with
    | nil => exact last x first.1 first.2
    | cons y ys =>
      rw [joined,at_comma _ _ first.1,ih (fun a h => good a (.tail _ h))]

#print axioms nested
#print axioms recover
end JsArguments
