import ConditionalEval
import TextSize

namespace Utf8SQL
open ConditionalEval
abbrev Units := List Nat

def scalar (n : Nat) := n < 0xd800 ∨ (0xdfff < n ∧ n < 0x110000)

def encodeOne (n : Nat) : Units :=
  if n < 128 then [n]
  else if n < 2048 then [192 + n/64, 128 + n%64]
  else if n < 65536 then [224 + n/4096, 128 + n/64%64, 128 + n%64]
  else [240 + n/262144, 128 + n/4096%64, 128 + n/64%64, 128 + n%64]

def encode (xs : Units) := xs.flatMap encodeOne

theorem byte_count (xs : Units) : (encode xs).length = TextSize.encoded false xs := by
  have one (n : Nat) : (encodeOne n).length = TextSize.width false n := by
    simp only [encodeOne, TextSize.width, Bool.false_or, decide_eq_true_eq]
    split <;> first | rfl | split <;> first | rfl | split <;> rfl
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    simp only [encode, TextSize.encoded, List.flatMap_cons, List.length_append,
      List.map_cons, List.sum_cons, one] at *
    rw [ih]

def continuation (b : Nat) : Bool := 128 ≤ b && b < 192

-- Lower and upper bounds on the second byte exclude overlong
-- sequences, surrogate code points and values above U+10FFFF.
def second (a b : Nat) : Bool :=
  continuation b && (a != 224 || 160 ≤ b) && (a != 237 || b < 160) &&
    (a != 240 || 144 ≤ b) && (a != 244 || b < 144)

-- Return the next scalar and remaining bytes. A single bad byte
-- becomes U+FFFD. A longer invalid prefix makes the call unsupported.
def read (a : Nat) (rest : Units) : Option (Nat × Units) :=
  let bad := some (65533, rest)
  if a < 128 then some (a, rest)
  else if a < 194 ∨ 244 < a then bad
  else match rest with
  | [] => bad
  | b :: bs =>
    if !(second a b) then bad
    else if a < 224 then some ((a-192)*64 + (b-128), bs)
    else match bs with
    | [] => none
    | c :: cs =>
      if !(continuation c) then none
      else if a < 240 then some ((a-224)*4096 + (b-128)*64 + (c-128), cs)
      else match cs with
      | [] => none
      | d :: ds =>
        if continuation d then
          some ((a-240)*262144 + (b-128)*4096 + (c-128)*64 + (d-128), ds)
        else none

theorem read_one (n : Nat) (h : scalar n) (tail : Units) :
    ∃ a rest, encodeOne n ++ tail = a :: rest ∧ read a rest = some (n, tail) := by
  unfold scalar at h
  unfold encodeOne
  split
  · refine ⟨n, tail, rfl, ?_⟩
    simp [read, show n < 128 by omega]
  · split
    · refine ⟨_, _, rfl, ?_⟩
      simp [read, second, continuation]
      repeat' first | omega | split | (simp; omega)
    · split
      · refine ⟨_, _, rfl, ?_⟩
        simp [read, second, continuation]
        repeat' first | omega | split | (simp; omega)
      · refine ⟨_, _, rfl, ?_⟩
        simp [read, second, continuation]
        repeat' first | omega | split | (simp; omega)

def scan : Nat → Units → Option Units
  | _, [] => some []
  | 0, _ :: _ => none
  | fuel+1, a :: rest => do
    let (n, tail) ← read a rest
    return n :: (← scan fuel tail)

theorem progress (a n : Nat) (xs ys : Units) (h : read a xs = some (n, ys)) :
    ys.length ≤ xs.length := by
  simp only [read] at h
  repeat' split at h
  all_goals simp_all only [Option.some.injEq, Prod.mk.injEq, List.length_cons]
  all_goals grind

theorem enough (xs : Units) (fuel : Nat) (h : xs.length ≤ fuel) :
    scan (fuel+1) xs = scan fuel xs := by
  induction fuel generalizing xs with
  | zero =>
    have : xs = [] := by simpa using h
    subst xs
    rfl
  | succ fuel ih =>
    cases xs with
    | nil => rfl
    | cons a xs =>
      conv => lhs; rw [scan]
      conv => rhs; rw [scan]
      cases eq : read a xs with
      | none => rfl
      | some pair =>
        rcases pair with ⟨n, ys⟩
        have p := progress a n xs ys eq
        have e := ih ys (by simp at h; omega)
        simp [e]

def decode (xs : Units) : Result Units :=
  match scan xs.length xs with
  | some ys => .val ys
  | none => .fail .unsupported

theorem step (a n : Nat) (xs ys : Units) (h : read a xs = some (n, ys)) :
    scan (a::xs).length (a::xs) = (scan ys.length ys).map (n :: ·) := by
  have p := progress _ _ _ _ h
  have eq (k : Nat) : scan (ys.length+k) ys = scan ys.length ys := by
    induction k with
    | zero => rfl
    | succ k ih => rw [← Nat.add_assoc, enough _ _ (by omega), ih]
  have e := eq (xs.length - ys.length)
  rw [Nat.add_sub_of_le p] at e
  simp only [List.length_cons, scan, h]
  cases hh : scan ys.length ys <;> simp [e, hh]

theorem prefix_scan (xs tail : Units) (ok : ∀ x ∈ xs, scalar x) :
    scan (encode xs ++ tail).length (encode xs ++ tail) =
      (scan tail.length tail).map (xs ++ ·) := by
  induction xs with
  | nil => simp [encode]
  | cons x xs ih =>
    rw [List.forall_mem_cons] at ok
    obtain ⟨a, rest, eq, h⟩ := read_one x ok.1 (encode xs ++ tail)
    have e : encode (x :: xs) ++ tail = a :: rest := by
      simpa [encode, List.append_assoc] using eq
    rw [e, step a x _ _ h, ih ok.2]
    cases scan tail.length tail <;> rfl

theorem round_trip (xs : Units) (ok : ∀ x ∈ xs, scalar x) :
    decode (encode xs) = .val xs := by
  have h := prefix_scan xs [] ok
  simp [scan] at h
  simp [decode, h]

theorem replacement (a : Nat) (xs ys : Units) (bad : read a xs = some (65533, xs))
    (ok : decode xs = .val ys) : decode (a :: xs) = .val (65533 :: ys) := by
  unfold decode at *
  rw [step _ _ _ _ bad]
  cases e : scan xs.length xs <;> simp [e] at ok ⊢
  exact ok

theorem refused (pre : Units) (ok : ∀ x ∈ pre, scalar x)
    (a : Nat) (xs : Units) (bad : read a xs = none) :
    decode (encode pre ++ a :: xs) = .fail .unsupported := by
  rw [decode, prefix_scan pre _ ok]
  simp [scan, bad]

theorem read_scalar (a n : Nat) (xs ys : Units) (h : read a xs = some (n, ys)) :
    scalar n := by
  simp only [read] at h
  repeat' split at h
  all_goals first | contradiction | skip
  all_goals simp [scalar, second, continuation] at *
  all_goals omega

theorem scan_scalar (xs out : Units) (k : Nat) (h : scan k xs = some out) :
    ∀ n ∈ out, scalar n := by
  induction k generalizing xs out with
  | zero => cases xs <;> simp [scan] at h <;> subst out; simp
  | succ k ih =>
    cases xs with
    | nil => simp [scan] at h; subst out; simp
    | cons a rest =>
      cases eq : read a rest with
      | none => simp [scan, eq] at h
      | some pair =>
        rcases pair with ⟨n, tail⟩
        cases e : scan k tail <;> simp [scan, eq, e] at h
        subst out
        exact List.forall_mem_cons.mpr ⟨read_scalar _ _ _ _ eq, ih _ _ e⟩

-- Strict CAST accepts only exact UTF-8. Re-encoding distinguishes a
-- replacement inserted by the decoder from a literal U+FFFD.
def strict (xs : Units) : Result Units :=
  match decode xs with
  | .val ys => if encode ys = xs then .val ys else .fail .runtime
  | _ => .fail .runtime

theorem exact_cast (xs ys : Units) :
    strict xs = .val ys ↔ (∀ y ∈ ys, scalar y) ∧ encode ys = xs := by
  constructor
  · unfold strict decode
    cases h : scan xs.length xs with
    | none => simp
    | some zs =>
      by_cases e : encode zs = xs
      · simp only [if_pos e, Result.val.injEq]
        rintro rfl
        exact ⟨scan_scalar _ _ _ h, e⟩
      · simp [e]
  · rintro ⟨ok, rfl⟩
    simp [strict, round_trip ys ok]

-- Missing continuation bytes and a following non-continuation have
-- the same effect once at least two bytes of a scalar were consumed.
def unfinished (a : Nat) : Units → Bool
  | [] => false
  | b :: bs =>
    a ≥ 224 && a ≤ 244 && second a b &&
      match bs with
      | [] => true
      | c :: cs => !continuation c || (a ≥ 240 && !(cs.head?.any continuation))

theorem refusal_iff (a : Nat) (xs : Units) : read a xs = none ↔ unfinished a xs = true := by
  match xs with
  | [] => simp [read, unfinished]; split <;> simp
  | b :: bs =>
    by_cases lead : 224 ≤ a ∧ a ≤ 244 ∧ second a b = true
    · obtain ⟨lo, hi, secondOk⟩ := lead
      have h : ¬(a < 194 ∨ 244 < a) := by omega
      simp only [read, if_neg (by omega : ¬a < 128), if_neg h, secondOk,
        Bool.not_true, Bool.false_eq_true, if_false, if_neg (by omega : ¬a < 224),
        unfinished, decide_eq_true lo, decide_eq_true hi, Bool.true_and]
      cases bs with
      | nil => simp
      | cons c cs =>
        by_cases w : a < 240
        · simp [w, show ¬a ≥ 240 by omega]
        · have ww : a ≥ 240 := by omega
          cases cs with
          | nil => cases hc : continuation c <;> simp [hc, w, ww]
          | cons d ds =>
            cases hc : continuation c <;> cases hd : continuation d <;> simp [hc, hd, w, ww]
    · have reject : unfinished a (b::bs) = false := by
        simp [unfinished]
        grind
      rw [reject]
      simp only [read]
      split
      · simp
      split
      · simp
      split
      · simp
      rw [if_pos (by simp_all)]
      simp

theorem one_byte (a : Nat) (h : 128 ≤ a) : decode [a] = .val [65533] := by
  have bad : read a [] = some (65533, []) := by
    simp [read, show ¬a < 128 by omega]
  exact replacement _ _ _ bad (by rfl)

#print axioms refusal_iff
#print axioms one_byte
#print axioms read_scalar
#print axioms scan_scalar
#print axioms exact_cast
#print axioms progress
#print axioms enough
#print axioms step
#print axioms prefix_scan
#print axioms round_trip
#print axioms replacement
#print axioms refused
#print axioms byte_count
#print axioms read_one
end Utf8SQL
