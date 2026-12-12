import Join

namespace JoinTrial.SemiJoin

open JoinTrial

/-- The correlated subquery `EXISTS (SELECT 1 FROM parents WHERE sqlEq child parent.key)`. -/
def hasHit (parents : List Parent) (child : Key) : Bool :=
  !(hits child parents).isEmpty

/-- `child EXISTS` semi-join: keep each child occurrence that has a hit. -/
def existsRows (children : List Key) (parents : List Parent) : List Key :=
  children.filter (hasHit parents)

/-- `NOT EXISTS` anti-join: keep each child occurrence that has no hit. -/
def notExistsRows (children : List Key) (parents : List Parent) : List Key :=
  children.filter fun child => !hasHit parents child

theorem hasHit_iff (parents : List Parent) (child : Key) :
    hasHit parents child = true ↔ 0 < (hits child parents).length := by
  unfold hasHit
  cases rows : hits child parents <;> simp

theorem not_hasHit_iff (parents : List Parent) (child : Key) :
    hasHit parents child = false ↔ hits child parents = [] := by
  unfold hasHit
  cases rows : hits child parents <;> simp

/-- A NULL child never has a hit, so it always lands in `NOT EXISTS`. -/
theorem null_not_exists (parents : List Parent) : hasHit parents none = false := by
  rw [not_hasHit_iff]
  apply List.filter_eq_nil_iff.mpr
  intro parent _
  simp [sqlEq]

/-- EXISTS and NOT EXISTS partition the child bag: same occurrences, any order. -/
theorem partition (children : List Key) (parents : List Parent) :
    List.Perm (existsRows children parents ++ notExistsRows children parents) children :=
  List.filter_append_perm _ _

/-- The partition pointwise: every key's occurrence counts add. -/
theorem partition_count (children : List Key) (parents : List Parent) (key : Key) :
    (existsRows children parents).count key + (notExistsRows children parents).count key =
      children.count key := by
  rw [← List.count_append]
  exact (partition children parents).count_eq key

theorem partition_length (children : List Key) (parents : List Parent) :
    (existsRows children parents).length + (notExistsRows children parents).length =
      children.length := by
  rw [← List.length_append]
  exact (partition children parents).length_eq

/-- Without any key premise, the projected INNER join repeats each child once per hit. -/
theorem projectedInner_eq_replicate (children : List Key) (parents : List Parent) :
    childOnly (innerJoin children parents) =
      children.flatMap fun child => List.replicate (hits child parents).length child := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    have tail : childOnly (innerJoin rest parents) =
        rest.flatMap fun child => List.replicate (hits child parents).length child := ih
    have head : childOnly (innerRows child parents) =
        List.replicate (hits child parents).length child := by
      unfold childOnly innerRows
      rw [List.map_map]
      exact List.map_const' ..
    unfold childOnly at head tail ⊢
    simp only [innerJoin, List.flatMap_cons, List.map_append] at tail ⊢
    rw [head, tail]

theorem projectedInnerRows_of_atMostOne (child : Key) (parents : List Parent)
    (bound : (hits child parents).length ≤ 1) :
    childOnly (innerRows child parents) = if hasHit parents child then [child] else [] := by
  unfold innerRows childOnly hasHit
  cases rows : hits child parents with
  | nil => simp
  | cons parent more =>
    cases more with
    | nil => simp
    | cons => simp [rows] at bound

/-- Under `AtMostOne`, projecting the INNER join gives exactly the EXISTS semi-join. -/
theorem projectedInner_eq_exists {children : List Key} {parents : List Parent}
    (bound : AtMostOne children parents) :
    childOnly (innerJoin children parents) = existsRows children parents := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    have tail : childOnly (innerJoin rest parents) = existsRows rest parents :=
      ih fun key mem => bound key (List.mem_cons_of_mem child mem)
    have head := projectedInnerRows_of_atMostOne child parents (bound child List.mem_cons_self)
    unfold childOnly at head tail ⊢
    simp only [innerJoin, List.flatMap_cons, List.map_append] at tail ⊢
    rw [head, tail]
    unfold existsRows
    rw [List.filter_cons]
    cases hasHit parents child <;> simp

/-- LEFT rows whose parent is absent are exactly NOT EXISTS, with no key premise. -/
theorem unmatchedLeft_eq_notExists (children : List Key) (parents : List Parent) :
    childOnly ((leftJoin children parents).filter fun row => row.2.isNone) =
      notExistsRows children parents := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    have head : ((leftRows child parents).filter fun row => row.2.isNone).map Prod.fst =
        if hasHit parents child then [] else [child] := by
      unfold leftRows innerRows hasHit
      cases rows : hits child parents with
      | nil => simp
      | cons parent more => simp
    unfold childOnly at ih ⊢
    simp only [leftJoin, List.flatMap_cons, List.filter_append, List.map_append] at ih ⊢
    rw [head, ih]
    unfold notExistsRows
    rw [List.filter_cons]
    cases hasHit parents child <;> simp

/-- Duplicate parent hits: INNER repeats the child while EXISTS keeps it once. -/
theorem duplicateCounterexample :
    ∃ children parents, ¬ AtMostOne children parents ∧
      childOnly (innerJoin children parents) ≠ existsRows children parents := by
  refine ⟨[some 0], [⟨some 0, true⟩, ⟨some 0, false⟩], ?_, ?_⟩
  · intro bound
    have limit := bound (some 0) List.mem_cons_self
    revert limit
    decide
  · decide

/-- Concretely: the duplicate case projects to `[0, 0]`, EXISTS gives `[0]`. -/
theorem duplicateValues :
    childOnly (innerJoin [some 0] [⟨some 0, true⟩, ⟨some 0, false⟩]) = [some 0, some 0] ∧
      existsRows [some 0] [⟨some 0, true⟩, ⟨some 0, false⟩] = [some 0] := by
  constructor <;> decide

#print axioms hasHit_iff
#print axioms not_hasHit_iff
#print axioms null_not_exists
#print axioms partition
#print axioms partition_count
#print axioms partition_length
#print axioms projectedInner_eq_replicate
#print axioms projectedInnerRows_of_atMostOne
#print axioms projectedInner_eq_exists
#print axioms unmatchedLeft_eq_notExists
#print axioms duplicateCounterexample
#print axioms duplicateValues

end JoinTrial.SemiJoin
