import LiteralCodec
import ConditionalEval

namespace HexSQL
open LiteralCodec ConditionalEval

def encodeBytes : Text → Text
  | [] => []
  | x :: xs => hexDigit (x / 16) :: hexDigit (x % 16) :: encodeBytes xs

def pairs : Text → Option Text
  | [] => some []
  | [_] => none
  | a :: b :: xs => do
    let hi ← digit a
    let lo ← digit b
    return (16 * hi + lo) :: (← pairs xs)

def padded (xs : Text) := if xs.length % 2 = 1 then 48 :: xs else xs

def decodeBytes (xs : Text) : Result Text :=
  match pairs (padded xs) with
  | some ys => .val ys
  | none => .fail .runtime

theorem encoded_length (xs : Text) : (encodeBytes xs).length = 2 * xs.length := by
  induction xs with
  | nil => rfl
  | cons x xs ih => simp [encodeBytes, ih]; omega

theorem invert (xs : Text) (h : ∀ x ∈ xs, x < 256) : pairs (encodeBytes xs) = some xs := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    rw [List.forall_mem_cons] at h
    simp [encodeBytes, pairs, digit_inverse _ (by omega : x / 16 < 16),
      digit_inverse _ (by omega : x % 16 < 16), ih h.2, Nat.div_add_mod]

theorem round_trip (xs : Text) (h : ∀ x ∈ xs, x < 256) :
    decodeBytes (encodeBytes xs) = .val xs := by
  simp [decodeBytes, padded, encoded_length, invert xs h]

theorem complete (xs : Text) : (pairs xs).isSome = true ↔
    xs.length % 2 = 0 ∧ ∀ c ∈ xs, (digit c).isSome = true := by
  induction xs using pairs.induct with
  | case1 => simp [pairs]
  | case2 a => simp [pairs]
  | case3 a b xs ih =>
    have parity : (xs.length + 1 + 1) % 2 = xs.length % 2 := by omega
    cases ha : digit a <;> cases hb : digit b <;>
      simp [pairs, ha, hb, parity]
    rw [← ih]
    cases pairs xs <;> rfl

theorem rejection (xs : Text) : decodeBytes xs = .fail .runtime ↔
    ∃ c ∈ xs, digit c = none := by
  have ok : (pairs (padded xs)).isSome = true ↔ ∀ c ∈ xs, (digit c).isSome = true := by
    rw [complete, padded]
    split
    · next h =>
      have e : (xs.length+1)%2 = 0 := by omega
      simp [e, show digit 48 = some 0 by rfl]
    · next h => simp [show xs.length % 2 = 0 by omega]
  have neg := not_congr ok
  simp at neg
  unfold decodeBytes
  cases h : pairs (padded xs) <;> simp [h] at neg ⊢ <;> grind

theorem digit_bound (c n : Nat) (h : digit c = some n) : n < 16 := by
  unfold digit at h
  repeat' first | split at h | contradiction | (simp at h; omega)

theorem pair_bound (xs ys : Text) (h : pairs xs = some ys) :
    xs.length = 2 * ys.length ∧ ∀ y ∈ ys, y < 256 := by
  induction xs using pairs.induct generalizing ys with
  | case1 => simp [pairs] at h; subst ys; simp
  | case2 => simp [pairs] at h
  | case3 a b xs ih =>
    cases ha : digit a <;> cases hb : digit b <;> cases ht : pairs xs <;>
      simp [pairs, ha, hb, ht] at h
    subst ys
    have := digit_bound _ _ ha
    have := digit_bound _ _ hb
    obtain ⟨len, range⟩ := ih _ ht
    rw [List.forall_mem_cons, List.length_cons, List.length_cons, List.length_cons]
    exact ⟨by omega, by omega, range⟩

theorem decoded_length (xs ys : Text) (h : decodeBytes xs = .val ys) :
    ys.length = (xs.length + 1) / 2 ∧ ∀ y ∈ ys, y < 256 := by
  unfold decodeBytes at h
  split at h <;> try contradiction
  next eq =>
    cases h
    obtain ⟨len, range⟩ := pair_bound _ _ eq
    refine ⟨?_, range⟩
    unfold padded at len
    split at len <;> try rw [List.length_cons] at len
    all_goals omega

#print axioms encoded_length
#print axioms invert
#print axioms round_trip
#print axioms complete
#print axioms rejection
#print axioms decoded_length
end HexSQL
