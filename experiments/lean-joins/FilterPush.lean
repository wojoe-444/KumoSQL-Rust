import Join

namespace JoinTrial.FilterPush
open JoinTrial

/-- A total child-only predicate: it reads only the child key and always returns a Bool
(never UNKNOWN), so WHERE keeps exactly the rows where it is `true`. -/
abbrev ChildPred := Key → Bool

/-- WHERE on the joined output with a child-only predicate. -/
def whereChild (p : ChildPred) (rows : List Joined) : List Joined :=
  rows.filter fun row => p row.1

/-- Filter the child input before joining. -/
def filterChildren (p : ChildPred) (children : List Key) : List Key :=
  children.filter p

/-- WHERE on the joined output with a right-side predicate. A NULL-extended row has no parent,
so `parent.active` is not TRUE and WHERE drops it. -/
def rightActive (row : Joined) : Bool :=
  match row.2 with
  | some parent => parent.active
  | none => false

def whereRightActive (rows : List Joined) : List Joined :=
  rows.filter rightActive

theorem filter_true' {α : Type} (l : List α) : l.filter (fun _ => true) = l := by
  induction l <;> simp_all

/-- Per-child rows: filtering them by a child-only predicate keeps all or none. -/
theorem innerRows_where (p : ChildPred) (child : Key) (parents : List Parent) :
    whereChild p (innerRows child parents) = if p child then innerRows child parents else [] := by
  unfold whereChild innerRows
  rw [List.filter_map]
  cases h : p child <;> simp [Function.comp_def, h, filter_true']

theorem leftRows_where (p : ChildPred) (child : Key) (parents : List Parent) :
    whereChild p (leftRows child parents) = if p child then leftRows child parents else [] := by
  unfold leftRows
  cases rows : innerRows child parents with
  | nil =>
    cases h : p child <;> simp [whereChild, h]
  | cons row more =>
    have := innerRows_where p child parents
    rw [rows] at this
    cases h : p child <;> simp_all

/-- Child-only WHERE commutes with INNER JOIN. -/
theorem innerJoin_filter (p : ChildPred) (children : List Key) (parents : List Parent) :
    innerJoin (filterChildren p children) parents = whereChild p (innerJoin children parents) := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    unfold filterChildren at ih ⊢
    unfold innerJoin at ih ⊢
    rw [List.flatMap_cons, whereChild, List.filter_append, ← whereChild, innerRows_where,
      ← whereChild, ← ih]
    cases h : p child <;> simp [h]

/-- Child-only WHERE commutes with LEFT JOIN. -/
theorem leftJoin_filter (p : ChildPred) (children : List Key) (parents : List Parent) :
    leftJoin (filterChildren p children) parents = whereChild p (leftJoin children parents) := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    unfold filterChildren at ih ⊢
    unfold leftJoin at ih ⊢
    rw [List.flatMap_cons, whereChild, List.filter_append, ← whereChild, leftRows_where,
      ← whereChild, ← ih]
    cases h : p child <;> simp [h]

/-- Child projection commutes: project-then-filter equals filter-then-project. -/
theorem childOnly_where (p : ChildPred) (rows : List Joined) :
    childOnly (whereChild p rows) = (childOnly rows).filter p := by
  unfold childOnly whereChild
  rw [List.filter_map]
  rfl

theorem leftJoin_filter_childOnly (p : ChildPred) (children : List Key) (parents : List Parent) :
    childOnly (leftJoin (filterChildren p children) parents) =
      (childOnly (leftJoin children parents)).filter p := by
  rw [leftJoin_filter, childOnly_where]

theorem innerJoin_filter_childOnly (p : ChildPred) (children : List Key) (parents : List Parent) :
    childOnly (innerJoin (filterChildren p children) parents) =
      (childOnly (innerJoin children parents)).filter p := by
  rw [innerJoin_filter, childOnly_where]

/-- Combined statement of the commuting square for both joins and the projection. -/
theorem childFilterCommutes (p : ChildPred) (children : List Key) (parents : List Parent) :
    innerJoin (filterChildren p children) parents = whereChild p (innerJoin children parents) ∧
    leftJoin (filterChildren p children) parents = whereChild p (leftJoin children parents) ∧
    childOnly (innerJoin (filterChildren p children) parents) =
      (childOnly (innerJoin children parents)).filter p ∧
    childOnly (leftJoin (filterChildren p children) parents) =
      (childOnly (leftJoin children parents)).filter p :=
  ⟨innerJoin_filter p children parents, leftJoin_filter p children parents,
    innerJoin_filter_childOnly p children parents, leftJoin_filter_childOnly p children parents⟩

/-! ### Right active WHERE is not the same as ON under LEFT -/

/-- What a right-side WHERE actually computes: it equals INNER JOIN against the active parents.
So WHERE-after-LEFT is an inner join in disguise. -/
theorem hits_active (child : Key) (parents : List Parent) :
    hits child (activeParents parents) = (hits child parents).filter Parent.active := by
  unfold hits activeParents
  rw [List.filter_filter, List.filter_filter]
  congr 1
  funext x
  exact Bool.and_comm _ _

theorem filter_rightActive_map (child : Key) (l : List Parent) :
    (l.map fun parent => ((child, some parent) : Joined)).filter rightActive =
      (l.filter Parent.active).map fun parent => ((child, some parent) : Joined) := by
  induction l with
  | nil => rfl
  | cons a l ih =>
    cases h : a.active <;> simp [rightActive, h, ih]

theorem leftRows_whereRightActive (child : Key) (parents : List Parent) :
    whereRightActive (leftRows child parents) = innerRows child (activeParents parents) := by
  unfold innerRows
  rw [hits_active]
  unfold whereRightActive leftRows innerRows
  generalize hits child parents = l
  cases l with
  | nil => simp [rightActive]
  | cons a l =>
    exact filter_rightActive_map child (a :: l)

/-- WHERE-after-LEFT equals INNER against active parents. -/
theorem leftJoin_whereRightActive (children : List Key) (parents : List Parent) :
    whereRightActive (leftJoin children parents) = innerJoin children (activeParents parents) := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    unfold leftJoin innerJoin at ih ⊢
    rw [List.flatMap_cons, List.flatMap_cons, whereRightActive, List.filter_append,
      ← whereRightActive, ← whereRightActive, leftRows_whereRightActive, ih]

/-- Moving the active filter from WHERE into ON changes LEFT output. -/
theorem whereToOnCounterexample :
    ∃ children parents,
      whereRightActive (leftJoin children parents) ≠ leftJoin children (activeParents parents) := by
  refine ⟨[some 0], [⟨some 0, false⟩], ?_⟩
  intro same
  cases same

/-- The ON form preserves every child; the WHERE form can drop it. -/
theorem whereToOnDropsChild :
    ∃ children parents,
      childOnly (whereRightActive (leftJoin children parents)) ≠
        childOnly (leftJoin children (activeParents parents)) := by
  refine ⟨[some 0], [⟨some 0, false⟩], ?_⟩
  intro same
  cases same

#print axioms innerRows_where
#print axioms leftRows_where
#print axioms innerJoin_filter
#print axioms leftJoin_filter
#print axioms childOnly_where
#print axioms childFilterCommutes
#print axioms leftJoin_whereRightActive
#print axioms whereToOnCounterexample
#print axioms whereToOnDropsChild

end JoinTrial.FilterPush
