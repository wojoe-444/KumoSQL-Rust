import Join

namespace JoinTrial.Fanout

open JoinTrial

/-- Number of parent rows an equality probe matches for one child key. -/
def matchCount (child : Key) (parents : List Parent) : Nat := (hits child parents).length

/-- Number of child rows with no match. -/
def unmatched (children : List Key) (parents : List Parent) : Nat :=
  (children.filter fun child => matchCount child parents = 0).length

def innerCount (children : List Key) (parents : List Parent) : Nat :=
  (children.map fun child => matchCount child parents).sum

def leftCount (children : List Key) (parents : List Parent) : Nat :=
  (children.map fun child => max (matchCount child parents) 1).sum

variable {children : List Key} {parents : List Parent}

theorem innerRows_length (child : Key) (parents : List Parent) :
    (innerRows child parents).length = matchCount child parents := by
  simp [innerRows, matchCount]

theorem leftRows_length (child : Key) (parents : List Parent) :
    (leftRows child parents).length = max (matchCount child parents) 1 := by
  unfold leftRows
  cases rows : innerRows child parents with
  | nil =>
    have zero : matchCount child parents = 0 := by
      rw [← innerRows_length child parents, rows]; rfl
    simp [zero]
  | cons row more =>
    have size : matchCount child parents = more.length + 1 := by
      rw [← innerRows_length child parents, rows]; rfl
    rw [size]
    simp

/-- LEFT pads a childless row, so the padded row is the child with no parent. -/
theorem leftRows_pad (zero : matchCount child parents = 0) :
    leftRows child parents = [(child, none)] := by
  unfold leftRows
  cases rows : innerRows child parents with
  | nil => rfl
  | cons row more =>
    have : matchCount child parents = more.length + 1 := by
      rw [← innerRows_length child parents, rows]; rfl
    omega

/-- Inner output cardinality is the sum of per-child match counts. -/
theorem innerJoin_length : (innerJoin children parents).length = innerCount children parents := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    change (innerRows child parents ++ innerJoin rest parents).length =
      innerCount (child :: rest) parents
    rw [List.length_append, innerRows_length, ih]
    simp [innerCount]

/-- Left output cardinality is the sum of per-child `max matches 1`. -/
theorem leftJoin_length : (leftJoin children parents).length = leftCount children parents := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    change (leftRows child parents ++ leftJoin rest parents).length =
      leftCount (child :: rest) parents
    rw [List.length_append, leftRows_length, ih]
    simp [leftCount]

/-- LEFT cardinality is INNER cardinality plus one padded row per unmatched child. -/
theorem leftCount_eq_inner_add_unmatched :
    leftCount children parents = innerCount children parents + unmatched children parents := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    simp only [leftCount, innerCount, unmatched, List.map_cons, List.sum_cons,
      List.filter_cons] at ih ⊢
    by_cases zero : matchCount child parents = 0
    · simp [zero]
      omega
    · simp [zero]
      omega

theorem leftJoin_length_eq_inner_add_unmatched :
    (leftJoin children parents).length =
      (innerJoin children parents).length + unmatched children parents := by
  rw [leftJoin_length, innerJoin_length, leftCount_eq_inner_add_unmatched]

theorem inner_le_left : (innerJoin children parents).length ≤ (leftJoin children parents).length := by
  rw [leftJoin_length_eq_inner_add_unmatched]
  exact Nat.le_add_right _ _

/-- Every child survives a LEFT join at least once. -/
theorem children_le_left : children.length ≤ (leftJoin children parents).length := by
  rw [leftJoin_length]
  induction children with
  | nil => exact Nat.le_refl 0
  | cons child rest ih =>
    simp only [leftCount, List.map_cons, List.sum_cons, List.length_cons] at ih ⊢
    have := Nat.le_max_right (matchCount child parents) 1
    omega

/-- Cardinality collapses to the child count when the fanout is exactly one. -/
theorem innerCount_of_exactlyOne (single : ExactlyOne children parents) :
    innerCount children parents = children.length := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    have tail := ih fun key mem => single key (List.mem_cons_of_mem child mem)
    have head : matchCount child parents = 1 := single child List.mem_cons_self
    simp only [innerCount, List.map_cons, List.sum_cons, List.length_cons] at tail ⊢
    rw [head, tail]
    omega

theorem leftCount_of_atMostOne (bound : AtMostOne children parents) :
    leftCount children parents = children.length := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    have tail := ih fun key mem => bound key (List.mem_cons_of_mem child mem)
    have head : matchCount child parents ≤ 1 := bound child List.mem_cons_self
    simp only [leftCount, List.map_cons, List.sum_cons, List.length_cons] at tail ⊢
    rw [tail]
    have : max (matchCount child parents) 1 = 1 := Nat.max_eq_right head
    omega

/-- Arithmetic behind masking: a missing child (0) and a duplicate (2) sum to two exact ones. -/
theorem compensation : (0 : Nat) + 2 = 1 + 1 := rfl

/-! ### Total count can mask a bag difference -/

def dup : List Parent := [⟨some 0, true⟩, ⟨some 0, true⟩]
def spread : List Parent := [⟨some 0, true⟩, ⟨some 1, true⟩]
def lopsided : List Parent := [⟨some 1, true⟩, ⟨some 1, true⟩, ⟨some 0, true⟩]
def pair : List Key := [some 0, some 1]

/-- INNER: key 1 is missing and key 0 is duplicated; the row count equals the child count
(2 = 2) but the child-side bag differs from `pair`. -/
theorem inner_masks_child_bag :
    (innerJoin pair dup).length = pair.length ∧
    ¬ (childOnly (innerJoin pair dup)).Perm pair := by
  refine ⟨by decide, ?_⟩
  decide

/-- INNER: two parent bags give the same total count but different row bags. -/
theorem inner_masks_row_bag :
    (innerJoin pair dup).length = (innerJoin pair spread).length ∧
    ¬ (childOnly (innerJoin pair dup)).Perm (childOnly (innerJoin pair spread)) := by
  refine ⟨by decide, ?_⟩
  decide

/-- LEFT: a missing child plus a duplicate (3 rows) against a different duplicate and no
missing child (3 rows); totals agree, row bags differ. -/
theorem left_masks_row_bag :
    (leftJoin pair dup).length = (leftJoin pair lopsided).length ∧
    ¬ (childOnly (leftJoin pair dup)).Perm (childOnly (leftJoin pair lopsided)) := by
  refine ⟨by decide, ?_⟩
  decide

/-- Bag-difference masking, packaged. Equal total counts do not imply bag equality, so a
cardinality check cannot certify a join rewrite when fanout and missing children both occur. -/
theorem count_does_not_determine_bag :
    ∃ (cs : List Key) (p q : List Parent),
      (innerJoin cs p).length = (innerJoin cs q).length ∧
      ¬ (childOnly (innerJoin cs p)).Perm (childOnly (innerJoin cs q)) :=
  ⟨pair, dup, spread, inner_masks_row_bag⟩

theorem count_does_not_determine_bag_left :
    ∃ (cs : List Key) (p q : List Parent),
      (leftJoin cs p).length = (leftJoin cs q).length ∧
      ¬ (childOnly (leftJoin cs p)).Perm (childOnly (leftJoin cs q)) :=
  ⟨pair, dup, lopsided, left_masks_row_bag⟩

#print axioms leftRows_length
#print axioms leftRows_pad
#print axioms innerJoin_length
#print axioms leftJoin_length
#print axioms leftCount_eq_inner_add_unmatched
#print axioms leftJoin_length_eq_inner_add_unmatched
#print axioms inner_le_left
#print axioms children_le_left
#print axioms innerCount_of_exactlyOne
#print axioms leftCount_of_atMostOne
#print axioms inner_masks_child_bag
#print axioms inner_masks_row_bag
#print axioms left_masks_row_bag
#print axioms count_does_not_determine_bag
#print axioms count_does_not_determine_bag_left

end JoinTrial.Fanout
