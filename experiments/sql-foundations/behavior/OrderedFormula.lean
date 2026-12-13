import BoolCertificate
import OrderedComparison

namespace OrderedSQL
open BoolCertificate JoinTrial.NullTruth

-- The two terms are x and y. Indices 0/1 test NULL, 2/3 test NaN,
-- and 4/5 are the two directed PairLe atoms from logic.rs.
def model (p : Pair) : Model
  | 0 => decide (p = .nullNull ∨ p = .nullNan ∨ p = .nullOrd)
  | 1 => decide (p = .nullNull ∨ p = .nanNull ∨ p = .ordNull)
  | 2 => decide (p = .nanNull ∨ p = .nanNan ∨ p = .nanOrd)
  | 3 => decide (p = .nullNan ∨ p = .nanNan ∨ p = .ordNan)
  | 4 => decide (p = .less ∨ p = .equal)
  | 5 => decide (p = .equal ∨ p = .greater)
  | _ => false

theorem model_cells (x y : Cell) :
    let m := model (classify x y)
    m 0 = decide (x = .null) ∧ m 1 = decide (y = .null) ∧
    m 2 = isNan x ∧ m 3 = isNan y ∧
    m 4 = holds (sql .le (classify x y)) ∧ m 5 = holds (sql .ge (classify x y)) := by
  cases x <;> cases y <;> try exact ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩
  rename_i a b
  simp only [classify]
  split
  · exact ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩
  · split <;> exact ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩

def classes : List Pair :=
  [.nullNull, .nullNan, .nullOrd, .nanNull, .nanNan, .nanOrd, .ordNull, .ordNan,
    .less, .equal, .greater]

theorem complete (p : Pair) : p ∈ classes := by cases p <;> decide

def predicate (op : Op) (neg : Bool) (p : Pair) :=
  if neg then not3 (sql op p) else sql op p

def verify (op : Op) (neg : Bool) (t f : Formula) : Bool :=
  classes.all fun p =>
    let v := predicate op neg p
    (t.value (model p) == holds v) && (f.value (model p) == holds (not3 v))

def Encodes (op : Op) (neg : Bool) (t f : Formula) : Prop :=
  ∀ x y : Cell, let p := classify x y
                let v := predicate op neg p
                (t.value (model p), f.value (model p)) = (holds v, holds (not3 v))

theorem checked {op : Op} {neg : Bool} {t f : Formula} (ok : verify op neg t f = true) :
    Encodes op neg t f := by
  intro x y
  have h := List.all_eq_true.mp ok _ (complete (classify x y))
  simp only [Bool.and_eq_true, beq_iff_eq] at h
  exact Prod.ext h.1 h.2

def code : Truth → Nat
  | .isTrue => 1
  | .isFalse => 0
  | .unknown => 2

def decode (x : Option Nat) := (x.map binary64).getD Cell.null

def observed (a b : Option Nat) : List Nat :=
  let p := classify (decode a) (decode b)
  [.eq, .ne, .lt, .le, .gt, .ge, .distinct, .same].flatMap fun op =>
    [code (sql op p), code (not3 (sql op p))]

#print axioms model_cells
#print axioms complete
#print axioms checked
end OrderedSQL
