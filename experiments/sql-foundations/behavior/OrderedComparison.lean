import NullTruth

/- Scalar comparison after coercion to a common domain. A rank is an
   order key, not a conversion of a floating-point number to an integer. -/
namespace OrderedSQL
open JoinTrial.NullTruth

inductive Cell where
  | null | nan | rank (key : Int)
  deriving DecidableEq

def isNan (v : Cell) : Bool := decide (v = .nan)

-- Magnitude bits increase from zero through positive infinity. Reversing
-- their order on the negative side also identifies both signed zeros.
def magnitude (bits : Nat) := bits % 9223372036854775808
def infinity : Nat := 9218868437227405312

def binary64 (bits : Nat) : Cell :=
  let m := magnitude bits
  if infinity < m then .nan
  else .rank (if bits < 9223372036854775808 then (m : Int) else -(m : Int))

theorem nan_bits (bits : Nat) :
    isNan (binary64 bits) = true ↔
      magnitude bits / 4503599627370496 = 2047 ∧ magnitude bits % 4503599627370496 ≠ 0 := by
  unfold binary64 isNan infinity magnitude
  dsimp
  split <;> simp <;> omega

example : binary64 0 = binary64 9223372036854775808 := by decide +kernel

inductive Pair where
  | nullNull | nullNan | nullOrd | nanNull | nanNan | nanOrd | ordNull | ordNan
  | less | equal | greater
  deriving DecidableEq

def classify : Cell → Cell → Pair
  | .null, .null => .nullNull
  | .null, .nan => .nullNan
  | .null, .rank _ => .nullOrd
  | .nan, .null => .nanNull
  | .nan, .nan => .nanNan
  | .nan, .rank _ => .nanOrd
  | .rank _, .null => .ordNull
  | .rank _, .nan => .ordNan
  | .rank a, .rank b => if a < b then .less else if a = b then .equal else .greater

inductive Op where
  | eq | ne | lt | le | gt | ge | distinct | same
  deriving DecidableEq

def opposite : Op → Op
  | .eq => .ne
  | .ne => .eq
  | .lt => .ge
  | .le => .gt
  | .gt => .le
  | .ge => .lt
  | .distinct => .same
  | .same => .distinct

def mirror : Op → Op
  | .lt => .gt
  | .gt => .lt
  | .le => .ge
  | .ge => .le
  | op => op

def ordered : Op → Bool
  | .lt | .le | .gt | .ge => true
  | _ => false

def missing : Pair → Bool
  | .nullNull | .nullNan | .nullOrd | .nanNull | .ordNull => true
  | _ => false

def unordered : Pair → Bool
  | .nanNan | .nanOrd | .ordNan => true
  | _ => false

def grouped : Pair → Bool
  | .nullNull | .nanNan | .equal => true
  | _ => false

def truth (b : Bool) : Truth := if b then .isTrue else .isFalse

def sql (op : Op) (p : Pair) : Truth :=
  match op with
  | .distinct => truth (!grouped p)
  | .same => truth (grouped p)
  | _ =>
    if missing p then .unknown else truth <| match op with
      | .eq => p == .equal
      | .ne => p != .equal
      | .lt => p == .less
      | .gt => p == .greater
      | .le => p == .less || p == .equal
      | .ge => p == .greater || p == .equal
      | _ => false

theorem grouping (a b : Cell) : grouped (classify a b) = decide (a = b) := by
  cases a <;> cases b <;> try rfl
  rename_i x y
  by_cases he : x = y
  · subst y; simp [classify, grouped]
  · by_cases hs : x < y <;> simp [classify, he, hs, grouped]

def reverse : Pair → Pair
  | .nullNan => .nanNull
  | .nanNull => .nullNan
  | .nullOrd => .ordNull
  | .ordNull => .nullOrd
  | .nanOrd => .ordNan
  | .ordNan => .nanOrd
  | .less => .greater
  | .greater => .less
  | p => p

theorem swap (a b : Cell) : classify b a = reverse (classify a b) := by
  cases a <;> cases b <;> try rfl
  rename_i x y
  by_cases h : x = y
  · subst y; simp [classify, reverse]
  · by_cases hs : x < y
    · have h' : ¬ y < x := by omega
      simp [classify, hs, h', Ne.symm h, reverse]
    · have h' : y < x := by omega
      simp [classify, hs, h', h, reverse]

theorem orient (op : Op) (a b : Cell) :
    sql (mirror op) (classify b a) = sql op (classify a b) := by
  rw [swap]
  cases classify a b <;> cases op <;> rfl

def hazard (op : Op) (p : Pair) := ordered op && unordered p

theorem mismatch (op : Op) (p : Pair) :
    not3 (sql op p) = sql (opposite op) p ↔ hazard op p = false := by
  cases op <;> cases p <;> decide

theorem hazard_iff (op : Op) (a b : Cell) :
    hazard op (classify a b) = true ↔
      ordered op = true ∧ a ≠ .null ∧ b ≠ .null ∧ (a = .nan ∨ b = .nan) := by
  cases a <;> cases b <;> simp [hazard, classify, unordered]
  rename_i x y
  by_cases h : x < y <;> by_cases he : x = y <;> simp [h, he]

-- Exactly the non-NULL unordered rows are lost in an unsafe WHERE flip.
theorem kept (op : Op) (p : Pair) :
    holds (not3 (sql op p)) = (holds (sql (opposite op) p) || hazard op p) ∧
    (hazard op p = true → holds (sql (opposite op) p) = false) := by
  cases op <;> cases p <;> decide

variable {R : Type}

theorem row_loss (op : Op) (view : R → Pair) (rows : List R) :
    (rows.filter (fun r => holds (not3 (sql op (view r))))).length =
    (rows.filter (fun r => holds (sql (opposite op) (view r)))).length +
    (rows.filter (fun r => hazard op (view r))).length := by
  induction rows with
  | nil => rfl
  | cons r rs ih =>
    obtain ⟨eq, disjoint⟩ := kept op (view r)
    simp only [List.filter_cons, eq]
    cases h : hazard op (view r) <;> simp [h] at disjoint ⊢
    · split <;> simp [ih] <;> omega
    · simp [disjoint, ih, Nat.add_assoc]

#print axioms nan_bits
#print axioms grouping
#print axioms orient
#print axioms mismatch
#print axioms hazard_iff
#print axioms row_loss
end OrderedSQL
