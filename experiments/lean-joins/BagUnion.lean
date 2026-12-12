import Join

namespace JoinTrial.BagUnion

/-- Child `UNION ALL` is list concatenation: duplicates and NULL keys are kept. -/
def unionAll (left right : List Key) : List Key := left ++ right

variable {left right : List Key} {parents : List Parent}

theorem innerJoin_unionAll :
    innerJoin (unionAll left right) parents = innerJoin left parents ++ innerJoin right parents := by
  simp [unionAll, innerJoin, List.flatMap_append]

theorem leftJoin_unionAll :
    leftJoin (unionAll left right) parents = leftJoin left parents ++ leftJoin right parents := by
  simp [unionAll, leftJoin, List.flatMap_append]

theorem childOnly_append (xs ys : List Joined) :
    childOnly (xs ++ ys) = childOnly xs ++ childOnly ys :=
  List.map_append

theorem childOnly_innerJoin_unionAll :
    childOnly (innerJoin (unionAll left right) parents) =
      childOnly (innerJoin left parents) ++ childOnly (innerJoin right parents) := by
  rw [innerJoin_unionAll, childOnly_append]

theorem childOnly_leftJoin_unionAll :
    childOnly (leftJoin (unionAll left right) parents) =
      childOnly (leftJoin left parents) ++ childOnly (leftJoin right parents) := by
  rw [leftJoin_unionAll, childOnly_append]

/-- Occurrence counts of any row predicate add, for INNER. -/
theorem countP_innerJoin_unionAll (row : Joined → Bool) :
    (innerJoin (unionAll left right) parents).countP row =
      (innerJoin left parents).countP row + (innerJoin right parents).countP row := by
  rw [innerJoin_unionAll, List.countP_append]

/-- Occurrence counts of any row predicate add, for LEFT. -/
theorem countP_leftJoin_unionAll (row : Joined → Bool) :
    (leftJoin (unionAll left right) parents).countP row =
      (leftJoin left parents).countP row + (leftJoin right parents).countP row := by
  rw [leftJoin_unionAll, List.countP_append]

/-- Occurrence counts of each projected child key add, for INNER. -/
theorem count_childOnly_innerJoin_unionAll (key : Key) :
    (childOnly (innerJoin (unionAll left right) parents)).count key =
      (childOnly (innerJoin left parents)).count key +
        (childOnly (innerJoin right parents)).count key := by
  rw [childOnly_innerJoin_unionAll, List.count_append]

/-- Occurrence counts of each projected child key add, for LEFT. -/
theorem count_childOnly_leftJoin_unionAll (key : Key) :
    (childOnly (leftJoin (unionAll left right) parents)).count key =
      (childOnly (leftJoin left parents)).count key +
        (childOnly (leftJoin right parents)).count key := by
  rw [childOnly_leftJoin_unionAll, List.count_append]

/-- Total output cardinality adds, for INNER and LEFT. -/
theorem length_innerJoin_unionAll :
    (innerJoin (unionAll left right) parents).length =
      (innerJoin left parents).length + (innerJoin right parents).length := by
  rw [innerJoin_unionAll, List.length_append]

theorem length_leftJoin_unionAll :
    (leftJoin (unionAll left right) parents).length =
      (leftJoin left parents).length + (leftJoin right parents).length := by
  rw [leftJoin_unionAll, List.length_append]

/-- Union with itself doubles the output: `UNION ALL` is not idempotent. -/
theorem length_leftJoin_unionAll_self :
    (leftJoin (unionAll left left) parents).length = 2 * (leftJoin left parents).length := by
  rw [length_leftJoin_unionAll]
  omega

/-- The join premises of `Join.lean` hold for a union exactly when they hold for both sides. -/
theorem covered_unionAll :
    Covered (unionAll left right) parents ↔ Covered left parents ∧ Covered right parents := by
  constructor
  · intro h
    exact ⟨fun c m => h c (List.mem_append_left right m),
      fun c m => h c (List.mem_append_right left m)⟩
  · rintro ⟨hl, hr⟩ c m
    rcases List.mem_append.mp m with m | m
    · exact hl c m
    · exact hr c m

theorem atMostOne_unionAll :
    AtMostOne (unionAll left right) parents ↔ AtMostOne left parents ∧ AtMostOne right parents := by
  constructor
  · intro h
    exact ⟨fun c m => h c (List.mem_append_left right m),
      fun c m => h c (List.mem_append_right left m)⟩
  · rintro ⟨hl, hr⟩ c m
    rcases List.mem_append.mp m with m | m
    · exact hl c m
    · exact hr c m

theorem exactlyOne_unionAll :
    ExactlyOne (unionAll left right) parents ↔
      ExactlyOne left parents ∧ ExactlyOne right parents := by
  constructor
  · intro h
    exact ⟨fun c m => h c (List.mem_append_left right m),
      fun c m => h c (List.mem_append_right left m)⟩
  · rintro ⟨hl, hr⟩ c m
    rcases List.mem_append.mp m with m | m
    · exact hl c m
    · exact hr c m

/-- The three `Join.lean` rewrites lift to a union whose sides each meet the premise. -/
theorem leftToInner_unionAll (hl : Covered left parents) (hr : Covered right parents) :
    leftJoin (unionAll left right) parents = innerJoin (unionAll left right) parents :=
  leftToInner (covered_unionAll.mpr ⟨hl, hr⟩)

theorem removeLeft_unionAll (hl : AtMostOne left parents) (hr : AtMostOne right parents) :
    childOnly (leftJoin (unionAll left right) parents) = unionAll left right :=
  removeLeft (atMostOne_unionAll.mpr ⟨hl, hr⟩)

theorem removeInner_unionAll (hl : ExactlyOne left parents) (hr : ExactlyOne right parents) :
    childOnly (innerJoin (unionAll left right) parents) = unionAll left right :=
  removeInner (exactlyOne_unionAll.mpr ⟨hl, hr⟩)

/-- The same rewrites also follow from the per-side results, by distribution. -/
theorem removeLeft_unionAll_by_parts (hl : AtMostOne left parents) (hr : AtMostOne right parents) :
    childOnly (leftJoin (unionAll left right) parents) = left ++ right := by
  rw [childOnly_leftJoin_unionAll, removeLeft hl, removeLeft hr]

/-- A union side that fails the premise breaks the union's premise: one bad side suffices. -/
theorem not_covered_unionAll_left (h : ¬ Covered left parents) :
    ¬ Covered (unionAll left right) parents :=
  fun c => h (covered_unionAll.mp c).1

/-- `UNION ALL` commutes only as a bag: counts agree, but the lists differ. -/
theorem count_leftJoin_unionAll_comm (row : Joined → Bool) :
    (leftJoin (unionAll left right) parents).countP row =
      (leftJoin (unionAll right left) parents).countP row := by
  rw [countP_leftJoin_unionAll, countP_leftJoin_unionAll]
  omega

theorem leftJoin_unionAll_order_counterexample :
    ∃ (left right : List Key) (parents : List Parent),
      leftJoin (unionAll left right) parents ≠ leftJoin (unionAll right left) parents := by
  refine ⟨[some 0], [none], [], ?_⟩
  intro same
  have head := congrArg (fun rows => rows.map Prod.fst) same
  simp [unionAll, leftJoin, leftRows, innerRows, hits] at head

#print axioms innerJoin_unionAll
#print axioms leftJoin_unionAll
#print axioms childOnly_innerJoin_unionAll
#print axioms childOnly_leftJoin_unionAll
#print axioms countP_innerJoin_unionAll
#print axioms countP_leftJoin_unionAll
#print axioms count_childOnly_innerJoin_unionAll
#print axioms count_childOnly_leftJoin_unionAll
#print axioms length_innerJoin_unionAll
#print axioms length_leftJoin_unionAll
#print axioms length_leftJoin_unionAll_self
#print axioms covered_unionAll
#print axioms atMostOne_unionAll
#print axioms exactlyOne_unionAll
#print axioms leftToInner_unionAll
#print axioms removeLeft_unionAll
#print axioms removeInner_unionAll
#print axioms removeLeft_unionAll_by_parts
#print axioms not_covered_unionAll_left
#print axioms count_leftJoin_unionAll_comm
#print axioms leftJoin_unionAll_order_counterexample

end JoinTrial.BagUnion
