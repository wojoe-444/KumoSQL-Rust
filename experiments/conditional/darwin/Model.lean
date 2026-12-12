abbrev Key := Option Int
abbrev RightBag := List Key

def sqlEq : Key → Key → Bool
  | some lhs, some rhs => lhs == rhs
  | _, _ => false

def hits (key : Key) (rows : RightBag) : Nat :=
  (rows.filter (sqlEq key)).length

def Included (child parent : RightBag) : Prop :=
  ∀ key, hits key child > 0 → hits key parent > 0

def Unique (rows : RightBag) : Prop := ∀ key, hits key rows ≤ 1

def pairs (lhs rhs : RightBag) : RightBag :=
  lhs.flatMap fun key => List.replicate (hits key rhs) key

theorem hits_append (key : Key) (lhs rhs : RightBag) :
    hits key (lhs ++ rhs) = hits key lhs + hits key rhs := by
  simp [hits, List.filter_append]

theorem hits_pairs (key : Key) (lhs rhs : RightBag) :
    hits key (pairs lhs rhs) = hits key lhs * hits key rhs := by
  induction lhs with
  | nil => simp [hits, pairs]
  | cons row rest ih =>
    change hits key (List.replicate (hits row rhs) row ++ pairs rest rhs) = _
    rw [hits_append, ih]
    by_cases same : sqlEq key row = true
    · have equal : key = row := by
        cases key <;> cases row <;> simp_all [sqlEq]
      subst row
      simp [hits, same, Nat.succ_mul, Nat.add_comm]
    · simp [hits, same]

theorem positive_product (lhs rhs : Nat) :
    lhs * rhs > 0 ↔ lhs > 0 ∧ rhs > 0 := by
  simp only [GT.gt, Nat.pos_iff_ne_zero, ne_eq, Nat.mul_eq_zero, not_or]

def inner (count : Nat) := count
def outer (count : Nat) := max 1 count
def semi (count : Nat) := min 1 count
def anti (count : Nat) := 1 - count

def project {Payload : Type} (rows : List (Key × Payload)) (copies : Key → Nat) :=
  rows.flatMap fun row => List.replicate (copies row.1) row.2

theorem liftCopies {Payload : Type} (rows : List (Key × Payload))
    {lhs rhs : Key → Nat} (same : ∀ key, lhs key = rhs key) :
    project rows lhs = project rows rhs := by
  unfold project
  simp only [same]
