import LiteralCodec

namespace Quoted
open LiteralCodec

/-- Raw printing excludes a final quote for triple delimiters and
    excludes both line break characters for short delimiters. -/
def boundary (s : Style) (xs : Text) : Bool :=
  if triple s then xs.getLast? != some (quote s)
  else !xs.contains 10 && !xs.contains 13

theorem boundary_tail (s : Style) (x : Nat) (xs : Text)
    (h : boundary s (x :: xs) = true) : boundary s xs = true := by
  unfold boundary at *
  split at h
  · cases xs <;> simp_all
  · simp_all

/-- A delimiter starting inside a raw value cannot be completed
    by appending more text if the printer's boundary guard holds. -/
theorem stable (s : Style) (x : Nat) (xs tail : Text)
    (h : boundary s (x :: xs) = true) :
    closes s (x :: (xs ++ tail)) = closes s (x :: xs) := by
  cases ht : triple s with
  | false => simp [closes, delimiter, ht, List.isPrefixOf]
  | true =>
    rcases xs with _ | ⟨y, _ | ⟨z,zs⟩⟩
    · simp [boundary, ht] at h
      simp [closes, delimiter, ht, List.isPrefixOf, Ne.symm h]
    · simp [boundary, ht] at h
      simp [closes, delimiter, ht, List.isPrefixOf, Ne.symm h]
    · simp [closes, delimiter, ht, List.isPrefixOf]

/-- Pair each backslash with the following scalar. This enforces even
    trailing parity and allows a protected delimiter inside the value. -/
def clear (s : Style) : Text → Bool
  | [] => true
  | x :: xs => !closes s (x :: xs) &&
    if x = 92 then
      match xs with
      | [] => false
      | _ :: ys => clear s ys
    else clear s xs

def rawOk (s : Style) (xs : Text) := boundary s xs && clear s xs

def rawScan (s : Style) : Nat → Text → Option (Text × Text)
  | 0, _ => none
  | n+1, xs =>
    if closes s xs then some ([], xs.drop (delimiter s).length)
    else match xs with
      | [] => none
      | x :: rest =>
        if triple s = false ∧ (x = 10 ∨ x = 13) then none
        else if x = 92 then
          match rest with
          | [] => none
          | y :: ys => (rawScan s n ys).map fun (body,tail) => (x :: y :: body, tail)
        else (rawScan s n rest).map fun (body,tail) => (x :: body, tail)

theorem scan_raw (s : Style) (xs tail : Text) (fuel : Nat)
    (safe : rawOk s xs = true) (enough : xs.length < fuel) :
    rawScan s fuel (xs ++ delimiter s ++ tail) = some (xs, tail) := by
  induction fuel generalizing xs with
  | zero => omega
  | succ n ih =>
    cases xs with
    | nil => simp [rawScan, close_here]
    | cons x xs =>
      obtain ⟨edge, pass⟩ := Bool.and_eq_true_iff.mp safe
      rw [clear.eq_def] at pass
      simp only [Bool.and_eq_true, Bool.not_eq_true'] at pass
      have tl := boundary_tail s x xs edge
      have line : ¬(triple s = false ∧ (x = 10 ∨ x = 13)) := by
        intro bad
        simp [boundary, bad.1] at edge
        grind
      rw [List.append_assoc, List.cons_append, rawScan.eq_def]
      dsimp only
      rw [stable _ _ _ _ edge, pass.1,
        if_neg (by decide : ¬false = true)]
      have more := pass.2
      simp only [List.length_cons] at enough
      by_cases back : x = 92
      · rw [if_pos back] at more
        cases xs with
        | nil => contradiction
        | cons y ys =>
          have good := Bool.and_eq_true_iff.mpr (And.intro (boundary_tail s y ys tl)
            (show clear s ys = true from more))
          have recursed := ih ys good (by simp at enough; omega)
          rw [List.append_assoc] at recursed
          simp [back, recursed]
      · rw [if_neg back] at more
        have recursed := ih xs (Bool.and_eq_true_iff.mpr ⟨tl,more⟩) (by omega)
        rw [List.append_assoc] at recursed
        simp [line, back, recursed]

def rendered (s : Style) (raw : Bool) (xs : Text) : Bool × Style × Text :=
  if raw && rawOk s xs then (true,s,xs)
  else
    let chosen := if raw then Style.single else s
    (false, chosen, encode chosen xs)

/-- A raw value that cannot be printed verbatim falls back to a
    non-raw single-quoted string. The decoded value is unchanged. -/
theorem print_read (s : Style) (raw : Bool) (xs tail : Text) (ok : domain s xs) :
    let (isRaw, style, body) := rendered s raw xs
    let input := body ++ delimiter style ++ tail
    let reader := if isRaw then rawScan else scan
    reader style (xs.length+1) input = some (xs, tail) := by
  unfold rendered
  by_cases h : (raw && rawOk s xs) = true
  · rw [if_pos h]
    exact scan_raw s xs tail (xs.length+1) (Bool.and_eq_true_iff.mp h).2 (by omega)
  · rw [if_neg h]
    cases raw
    · exact scan_encode s xs tail (xs.length+1) ok (by omega)
    · exact scan_encode .single xs tail (xs.length+1) (by simp [domain]) (by omega)

/-- SQLX checks for dollar-open-brace before processing a quoted
    character, including immediately following a backslash. -/
def openers : Text → Nat
  | [] => 0
  | x :: xs => (if x = 36 ∧ xs.head? = some 123 then 1 else 0) + openers xs

theorem brace_head (s : Style) (xs : Text) :
    (encode s xs).head? = some 123 ↔ xs.head? = some 123 := by
  cases xs with
  | nil => simp [encode]
  | cons x xs =>
    have := quote_cases s
    simp only [encode, List.flatMap_cons, atom]
    repeat' first | split | (simp <;> grind)

theorem count_atom (s : Style) (x : Nat) (tail : Text) :
    openers (atom s x ++ tail) =
      (if x = 36 ∧ tail.head? = some 123 then 1 else 0) + openers tail := by
  have q := quote_cases s
  have hd (v : Nat) : hexDigit v ≠ 36 := by unfold hexDigit; split <;> omega
  unfold atom
  repeat' first | split | (simp [openers, hd] <;> grind) | rfl

theorem opener_count (s : Style) (xs : Text) (ok : domain s xs) :
    openers (encode s xs) = openers xs := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    have tl : domain s xs := fun h y hy => ok h y (.tail _ hy)
    rw [show encode s (x :: xs) = atom s x ++ encode s xs by rfl,
      count_atom s x _, ih tl, openers.eq_2]
    simp only [brace_head]

theorem printed_openers (s : Style) (raw : Bool) (xs : Text) (ok : domain s xs) :
    openers (rendered s raw xs).2.2 = openers xs := by
  unfold rendered
  split
  · rfl
  · cases raw
    · exact opener_count s xs ok
    · exact opener_count .single xs (by simp [domain])

/-- Printer entry points. Bytes and identifiers never request raw
    output, even when a bytes token was originally raw. -/
def spelling (s : Style) (raw : Bool) (xs : Text) : Text :=
  let (isRaw, style, body) := rendered s raw xs
  let tag := if s = .bytes then [98] else if isRaw then [114] else []
  tag ++ delimiter style ++ body ++ delimiter style

theorem nonascii_identity (s : Style) (ordinary : s ≠ .bytes) (x : Nat) (h : x ≥ 128) :
    atom s x = [x] := by
  have := quote_cases s
  unfold atom
  repeat' first | split | rfl | grind

theorem nonascii_text (s : Style) (ordinary : s ≠ .bytes) (xs : Text)
    (high : ∀ x ∈ xs, x ≥ 128) : encode s xs = xs := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    rw [show encode s (x :: xs) = atom s x ++ encode s xs by rfl,
        nonascii_identity s ordinary x (high x (.head _)), ih (fun y hy => high y (.tail _ hy))]
    rfl

/-- A nonempty escaped short literal cannot start a triple delimiter.
    An empty short literal uses exactly two quotes when printed alone. -/
theorem short_start (s : Style) (xs : Text) (short : triple s = false) :
    [quote s, quote s, quote s].isPrefixOf
      (delimiter s ++ encode s xs ++ delimiter s) = false := by
  cases xs with
  | nil => simp [delimiter, short, encode, List.isPrefixOf]
  | cons x xs =>
    have ⟨c,cs,eq,h⟩ := first_ne s x (encode s xs)
    rw [show encode s (x :: xs) = atom s x ++ encode s xs by rfl, eq]
    simp [delimiter, short, List.isPrefixOf, Ne.symm h]

#print axioms nonascii_identity
#print axioms nonascii_text
#print axioms short_start
#print axioms stable
#print axioms scan_raw
#print axioms print_read
#print axioms opener_count
#print axioms printed_openers
end Quoted
