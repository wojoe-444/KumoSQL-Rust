/- Canonical literal spellings in token.rs and printer.rs. Natural numbers
   represent Unicode scalar values for text and octets for bytes. -/
namespace LiteralCodec
abbrev Text := List Nat

inductive Style where
  | single | double | tripleSingle | tripleDouble | ident | bytes
  deriving DecidableEq

def quote : Style → Nat
  | .double | .tripleDouble => 34
  | .ident => 96
  | _ => 39

def triple : Style → Bool
  | .tripleSingle | .tripleDouble => true
  | _ => false

def delimiter (s : Style) : Text :=
  if triple s then [quote s, quote s, quote s] else [quote s]

theorem quote_cases (s : Style) : quote s = 34 ∨ quote s = 39 ∨ quote s = 96 := by
  cases s <;> decide

def hexDigit (n : Nat) := if n < 10 then n + 48 else n + 87

def digit (c : Nat) : Option Nat :=
  if 48 ≤ c ∧ c ≤ 57 then some (c - 48)
  else if 65 ≤ c ∧ c ≤ 70 then some (c - 55)
  else if 97 ≤ c ∧ c ≤ 102 then some (c - 87)
  else none

theorem digit_iff (c : Nat) : (digit c).isSome = true ↔
    (48 ≤ c ∧ c ≤ 57) ∨ (65 ≤ c ∧ c ≤ 70) ∨ (97 ≤ c ∧ c ≤ 102) := by
  unfold digit
  repeat' first | split | (simp; omega)

theorem digit_inverse (n : Nat) (h : n < 16) : digit (hexDigit n) = some n := by
  unfold digit hexDigit
  repeat' first | split | simp | omega

/-- Consume exactly the requested number of hexadecimal digits. -/
def readHex : Nat → Nat → Text → Option (Nat × Text)
  | 0, acc, xs => some (acc, xs)
  | _ + 1, _, [] => none
  | k + 1, acc, c :: cs => do
    let d ← digit c
    readHex k (16 * acc + d) cs

theorem readHex_iff (n acc : Nat) (xs : Text) :
    (readHex n acc xs).isSome = true ↔
      n ≤ xs.length ∧ ∀ c ∈ xs.take n, (digit c).isSome = true := by
  induction n generalizing xs acc with
  | zero => simp [readHex]
  | succ n ih =>
    cases xs with
    | nil => simp [readHex]
    | cons c cs =>
      cases e : digit c <;> simp [readHex, e, ih, and_comm]

theorem signed_rejected (n acc : Nat) (xs : Text) :
    readHex (n+1) acc (43 :: xs) = none ∧ readHex (n+1) acc (45 :: xs) = none := by
  constructor <;> rfl

theorem hex_pair (x : Nat) (h : x < 256) (tail : Text) :
    readHex 2 0 (hexDigit (x / 16) :: hexDigit (x % 16) :: tail) = some (x, tail) := by
  simp [readHex, digit_inverse _ (show x / 16 < 16 by omega),
    digit_inverse _ (show x % 16 < 16 by omega), Nat.div_add_mod]

/-- UTF-8 lengths of the invalid escape's leading backslash and next
    scalar. The two-byte shortcut works precisely for an ASCII scalar. -/
theorem error_boundary (start size : Nat) :
    start + 2 = start + 1 + size ↔ size = 1 := by omega

def atom (s : Style) (x : Nat) : Text :=
  if x = 92 ∨ x = quote s then [92, x]
  else if x = 10 ∧ triple s = false then [92, 110]
  else if x = 13 ∧ s ≠ .ident then [92, 114]
  else if x = 9 ∧ s ≠ .ident then [92, 116]
  else if s ≠ .ident ∧ (x < 32 ∨ x = 127 ∨ (s = .bytes ∧ x ≥ 128)) then
    [92, 120, hexDigit (x / 16), hexDigit (x % 16)]
  else [x]

def encode (s : Style) (xs : Text) := xs.flatMap (atom s)

def domain (s : Style) (xs : Text) := s = .bytes → ∀ x ∈ xs, x < 256

/-- The subset of simple escapes emitted by the printer. -/
def short (c : Nat) : Option Nat :=
  if c = 110 then some 10
  else if c = 114 then some 13
  else if c = 116 then some 9
  else if c = 92 ∨ c = 34 ∨ c = 39 ∨ c = 96 then some c
  else none

def readAtom : Text → Option (Nat × Text)
  | [] => none
  | x :: xs =>
    if x = 92 then
      match xs with
      | [] => none
      | y :: ys => if y = 120 then readHex 2 0 ys else (short y).map (·, ys)
    else some (x,xs)

theorem read_atom (s : Style) (x : Nat) (tail : Text) (ok : s = .bytes → x < 256) :
    readAtom (atom s x ++ tail) = some (x, tail) := by
  have q := quote_cases s
  unfold atom
  split
  · rename_i special
    rcases special with rfl | rfl
    · rfl
    · rcases q with q | q | q <;> rw [q] <;> rfl
  · split
    · rename_i lf; rw [lf.1]; rfl
    · split
      · rename_i cr; rw [cr.1]; rfl
      · split
        · rename_i tab; rw [tab.1]; rfl
        · split
          · exact hex_pair x (by grind) tail
          · simp only [List.singleton_append, readAtom, if_neg (by grind : x ≠ 92)]

def closes (s : Style) (xs : Text) : Bool := (delimiter s).isPrefixOf xs

theorem close_here (s : Style) (tail : Text) :
    closes s (delimiter s ++ tail) = true := by
  simp [closes, List.isPrefixOf_iff_prefix]

theorem first_ne (s : Style) (x : Nat) (tail : Text) :
    ∃ c cs, atom s x ++ tail = c :: cs ∧ c ≠ quote s := by
  have := quote_cases s
  unfold atom
  repeat' first | split | (simp; grind)

theorem not_close (s : Style) (x : Nat) (tail : Text) :
    closes s (atom s x ++ tail) = false := by
  obtain ⟨c,cs,e,h⟩ := first_ne s x tail
  rw [e, closes, delimiter]
  split <;> simp [List.isPrefixOf, Ne.symm h]

/-- Body scanner starting just after the opening delimiter. Fuel is an
    upper bound on the number of decoded characters, including the stop. -/
def scan (s : Style) : Nat → Text → Option (Text × Text)
  | 0, _ => none
  | n+1, xs =>
    if closes s xs then some ([], xs.drop (delimiter s).length)
    else do
      let (c, rest) ← readAtom xs
      let (body, tail) ← scan s n rest
      return (c :: body, tail)

theorem scan_encode (s : Style) (xs tail : Text) (fuel : Nat)
    (ok : domain s xs) (enough : xs.length < fuel) :
    scan s fuel (encode s xs ++ delimiter s ++ tail) = some (xs, tail) := by
  induction xs generalizing fuel with
  | nil =>
    cases fuel with
    | zero => omega
    | succ n => simp [encode, scan, close_here]
  | cons x xs ih =>
    cases fuel with
    | zero => omega
    | succ n =>
      have hd : s = .bytes → x < 256 := fun h => ok h x (.head _)
      have tl : domain s xs := fun h y hy => ok h y (.tail _ hy)
      rw [show encode s (x :: xs) = atom s x ++ encode s xs by rfl,
        List.append_assoc, List.append_assoc, scan, not_close, if_neg (by decide : ¬false = true),
        read_atom _ _ _ hd]
      have rest := ih n tl (by simp at enough; omega)
      rw [List.append_assoc] at rest
      simp [rest]

theorem injective (s : Style) (xs ys : Text) (hx : domain s xs) (hy : domain s ys)
    (equal : encode s xs = encode s ys) : xs = ys := by
  have a := scan_encode s xs [] (xs.length + ys.length + 1) hx (by omega)
  have b := scan_encode s ys [] (xs.length + ys.length + 1) hy (by omega)
  rw [equal, b] at a
  exact congrArg Prod.fst (Option.some.inj a).symm

#print axioms digit_iff
#print axioms readHex_iff
#print axioms signed_rejected
#print axioms hex_pair
#print axioms read_atom
#print axioms not_close
#print axioms scan_encode
#print axioms injective
end LiteralCodec
