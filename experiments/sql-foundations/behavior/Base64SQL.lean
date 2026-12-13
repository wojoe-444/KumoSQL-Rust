import ConditionalEval

namespace Base64SQL
open ConditionalEval
abbrev Units := List Nat
def octets (xs : Units) := ∀ x ∈ xs, x < 256

def symbol (n : Nat) : Nat :=
  if n < 26 then 65+n else if n < 52 then 97+(n-26)
  else if n < 62 then 48+(n-52) else if n = 62 then 43 else 47

-- The decoder re-encodes the candidate. A placeholder for a bad
-- character cannot pass this equality check.
def value (x : Nat) : Nat :=
  if 65 ≤ x ∧ x ≤ 90 then x-65 else if 97 ≤ x ∧ x ≤ 122 then x-97+26
  else if 48 ≤ x ∧ x ≤ 57 then x-48+52 else if x = 43 then 62
  else if x = 47 then 63 else 0

theorem inverse (n : Nat) (h : n < 64) : value (symbol n) = n := by
  unfold symbol
  repeat' first | split | (unfold value; repeat' first | split | omega)

theorem symbol_ne_pad (n : Nat) : symbol n ≠ 61 := by
  unfold symbol
  repeat' first | split | omega

theorem six_bits (x : Nat) : value x < 64 := by
  unfold value
  repeat' first | split | omega

def encode : Units → Units
  | [] => []
  | [a] => [symbol (a/4), symbol (a%4*16), 61, 61]
  | [a,b] => [symbol (a/4), symbol (a%4*16 + b/16), symbol (b%16*4), 61]
  | a :: b :: c :: xs =>
    symbol (a/4) :: symbol (a%4*16 + b/16) ::
    symbol (b%16*4 + c/64) :: symbol (c%64) :: encode xs

def candidate : Units → Units
  | a :: b :: c :: d :: xs =>
    let x := value a * 4 + value b / 16
    let y := value b % 16 * 16 + value c / 4
    let z := value c % 4 * 64 + value d
    if c = 61 then [x] else if d = 61 then [x,y] else x :: y :: z :: candidate xs
  | _ => []

def decode (s : Units) : Result Units :=
  let bytes := candidate s
  if encode bytes = s then .val bytes else .fail .unsupported

theorem length (xs : Units) : (encode xs).length = 4 * ((xs.length + 2) / 3) := by
  induction xs using encode.induct with
  | case1 | case2 | case3 => simp [encode]
  | case4 a b c xs ih => simp only [encode, List.length_cons, ih]; omega

theorem recover (xs : Units) (h : octets xs) : candidate (encode xs) = xs := by
  induction xs using encode.induct with
  | case1 => rfl
  | case2 a =>
    have ha := h a (by simp)
    simp only [encode, candidate, if_true, inverse _ (by omega : a/4 < 64),
      inverse _ (by omega : a%4*16 < 64), List.cons.injEq, and_true]
    omega
  | case3 a b =>
    have ha := h a (by simp)
    have hb := h b (by simp)
    simp only [encode, candidate, if_true, if_neg (symbol_ne_pad _),
      inverse _ (by omega : a/4 < 64), inverse _ (by omega : a%4*16+b/16 < 64),
      inverse _ (by omega : b%16*4 < 64), List.cons.injEq, and_true]
    omega
  | case4 a b c xs ih =>
    simp only [octets, List.forall_mem_cons] at h
    simp only [encode, candidate, if_neg (symbol_ne_pad _),
      inverse _ (by omega : a/4 < 64), inverse _ (by omega : a%4*16+b/16 < 64),
      inverse _ (by omega : b%16*4+c/64 < 64), inverse _ (by omega : c%64 < 64),
      ih h.2.2.2, List.cons.injEq, and_true]
    omega

theorem bounded (s : Units) : octets (candidate s) := by
  induction s using candidate.induct with
  | case1 a b d xs =>
    have := six_bits a
    have := six_bits b
    simp [octets, candidate]
    omega
  | case2 a b c xs hc =>
    have := six_bits a
    have := six_bits b
    have := six_bits c
    simp [octets, candidate, hc]
    omega
  | case3 a b c d xs hc hd ih =>
    have := six_bits a
    have := six_bits b
    have := six_bits c
    have := six_bits d
    simp only [candidate, if_neg hc, if_neg hd, octets, List.forall_mem_cons] at *
    exact ⟨by omega, by omega, by omega, ih⟩
  | case4 s h =>
    match s with
    | [] | [_] | [_,_] | [_,_,_] => simp [octets, candidate]
    | _ :: _ :: _ :: _ :: _ => exact False.elim (h _ _ _ _ _ rfl)

theorem round_trip (xs : Units) (h : octets xs) : decode (encode xs) = .val xs := by
  simp [decode, recover xs h]

theorem canonical (s xs : Units) : decode s = .val xs ↔ octets xs ∧ encode xs = s := by
  constructor
  · intro h
    simp only [decode] at h
    split at h <;> try contradiction
    cases h
    exact ⟨bounded s, by assumption⟩
  · rintro ⟨h, rfl⟩
    exact round_trip _ h

theorem unsupported (s : Units) :
    decode s = .fail .unsupported ↔ ¬ ∃ xs, octets xs ∧ encode xs = s := by
  simp only [← canonical]
  simp only [decode]
  split <;> simp

theorem injective (a b : Units) (ha : octets a) (hb : octets b) (h : encode a = encode b) :
    a = b := by rw [← recover a ha, h, recover b hb]

theorem padding_two (a b : Nat) (ha : a < 64) (hb : b < 64) :
    decode [symbol a, symbol b, 61, 61] = .val [a*4 + b/16] ↔ b % 16 = 0 := by
  rw [canonical]
  have ok : octets [a*4 + b/16] := by simp [octets]; omega
  have hi : (a*4 + b/16) / 4 = a := by omega
  have lo : (a*4 + b/16) % 4 * 16 = b/16*16 := by omega
  rw [encode, hi, lo]
  simp [ok]
  constructor
  · intro e
    have := congrArg value e
    rw [inverse _ (by omega), inverse _ hb] at this
    omega
  · intro h
    rw [show b/16*16 = b by omega]

theorem padding_one (a b c : Nat) (ha : a < 64) (hb : b < 64) (hc : c < 64) :
    decode [symbol a, symbol b, symbol c, 61] =
      .val [a*4 + b/16, b%16*16 + c/4] ↔ c % 4 = 0 := by
  rw [canonical]
  have ok : octets [a*4 + b/16, b%16*16 + c/4] := by simp [octets]; omega
  have hi : (a*4 + b/16) / 4 = a := by omega
  have mid : (a*4 + b/16) % 4 * 16 + (b%16*16 + c/4) / 16 = b := by omega
  have lo : (b%16*16 + c/4) % 16 * 4 = c/4*4 := by omega
  rw [encode, hi, mid, lo]
  simp [ok]
  constructor
  · intro e
    have := congrArg value e
    rw [inverse _ (by omega), inverse _ hc] at this
    omega
  · intro h
    rw [show c/4*4 = c by omega]

theorem incomplete (s : Units) (h : s.length % 4 ≠ 0) :
    decode s = .fail .unsupported := by
  rw [unsupported]
  rintro ⟨xs, _, rfl⟩
  simp [length] at h

#print axioms padding_two
#print axioms padding_one
#print axioms incomplete
#print axioms inverse
#print axioms symbol_ne_pad
#print axioms six_bits
#print axioms length
#print axioms recover
#print axioms bounded
#print axioms round_trip
#print axioms canonical
#print axioms unsupported
#print axioms injective
end Base64SQL
