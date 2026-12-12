namespace JoinTrial

abbrev Key := Option Nat

structure Parent where
  key : Key
  active : Bool

abbrev Joined := Key × Option Parent

def sqlEq : Key → Key → Bool
  | some child, some parent => child == parent
  | _, _ => false

def activeParents (parents : List Parent) := parents.filter Parent.active

def hits (child : Key) (parents : List Parent) :=
  parents.filter fun parent => sqlEq child parent.key

def innerRows (child : Key) (parents : List Parent) : List Joined :=
  (hits child parents).map fun parent => (child, some parent)

def leftRows (child : Key) (parents : List Parent) : List Joined :=
  match innerRows child parents with
  | [] => [(child, none)]
  | rows => rows

def innerJoin (children : List Key) (parents : List Parent) :=
  children.flatMap fun child => innerRows child parents

def leftJoin (children : List Key) (parents : List Parent) :=
  children.flatMap fun child => leftRows child parents

def childOnly (rows : List Joined) := rows.map Prod.fst

variable {children : List Key} {parents : List Parent}

def Covered (children : List Key) (parents : List Parent) :=
  ∀ child ∈ children, 0 < (hits child parents).length

def AtMostOne (children : List Key) (parents : List Parent) :=
  ∀ child ∈ children, (hits child parents).length ≤ 1

def ExactlyOne (children : List Key) (parents : List Parent) :=
  ∀ child ∈ children, (hits child parents).length = 1

theorem leftToInner (covered : Covered children parents) :
    leftJoin children parents = innerJoin children parents := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    have tail := ih fun key mem => covered key (List.mem_cons_of_mem child mem)
    have head : leftRows child parents = innerRows child parents := by
      have positive := covered child List.mem_cons_self
      unfold leftRows innerRows
      cases rows : hits child parents with
      | nil => simp [rows] at positive
      | cons => rfl
    change leftRows child parents ++ leftJoin rest parents =
      innerRows child parents ++ innerJoin rest parents
    rw [head, tail]

theorem removeLeft (bound : AtMostOne children parents) :
    childOnly (leftJoin children parents) = children := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    have tail := ih fun key mem => bound key (List.mem_cons_of_mem child mem)
    have head : childOnly (leftRows child parents) = [child] := by
      have limit := bound child List.mem_cons_self
      unfold leftRows innerRows
      cases rows : hits child parents with
      | nil => rfl
      | cons parent more =>
        cases more with
        | nil => rfl
        | cons => simp [rows] at limit
    exact List.map_append.trans (congr (congrArg List.append head) tail)

theorem removeInner (single : ExactlyOne children parents) :
    childOnly (innerJoin children parents) = children := by
  have covered : Covered children parents := fun child mem => by rw [single child mem]; decide
  have bound : AtMostOne children parents := fun child mem => Nat.le_of_eq (single child mem)
  rw [← leftToInner covered, removeLeft bound]

def ChildNotNull (children : List Key) := none ∉ children

def Inclusion (children : List Key) (parents : List Parent) :=
  ∀ key : Nat, some key ∈ children → ∃ parent ∈ parents, parent.key = some key

def ParentUnique (parents : List Parent) :=
  ∀ key : Nat, (hits (some key) parents).length ≤ 1

theorem coverageOfInclusion (nonNull : ChildNotNull children)
    (included : Inclusion children parents) : Covered children parents := by
  intro child mem
  cases child with
  | none => exact False.elim (nonNull mem)
  | some key =>
    obtain ⟨parent, present, same⟩ := included key mem
    exact List.length_pos_of_mem (List.mem_filter.mpr ⟨present, by simp [same, sqlEq]⟩)

theorem activeBound (unique : ParentUnique parents) :
    AtMostOne children (activeParents parents) := by
  intro child _
  cases child with
  | none =>
    have empty : hits none (activeParents parents) = [] := by
      apply List.filter_eq_nil_iff.mpr
      intro parent _
      simp [sqlEq]
    rw [empty]
    decide
  | some key =>
    have sub : (activeParents parents).Sublist parents := List.filter_sublist
    exact Nat.le_trans (sub.filter (fun parent => sqlEq (some key) parent.key)).length_le
      (unique key)

theorem filteredRewrites (nonNull : ChildNotNull children)
    (included : Inclusion children (activeParents parents)) (unique : ParentUnique parents) :
    leftJoin children (activeParents parents) = innerJoin children (activeParents parents) ∧
    childOnly (leftJoin children (activeParents parents)) = children ∧
    childOnly (innerJoin children (activeParents parents)) = children := by
  have covered : Covered children (activeParents parents) := coverageOfInclusion nonNull included
  have bound : AtMostOne children (activeParents parents) := activeBound unique
  have single : ExactlyOne children (activeParents parents) := fun child mem =>
    Nat.le_antisymm (bound child mem) (covered child mem)
  exact ⟨leftToInner covered, removeLeft bound, removeInner single⟩

theorem inactiveCounterexample :
    ∃ children parents, ChildNotNull children ∧ Inclusion children parents ∧ ParentUnique parents ∧
    ¬ Covered children (activeParents parents) ∧
    leftJoin children (activeParents parents) ≠ innerJoin children (activeParents parents) ∧
    childOnly (innerJoin children (activeParents parents)) ≠ children := by
  refine ⟨[some 0], [⟨some 0, false⟩], ?_, ?_, ?_, ?_, ?_, ?_⟩
  · simp [ChildNotNull]
  · intro key mem
    exact ⟨⟨some 0, false⟩, List.mem_cons_self, (List.mem_singleton.mp mem).symm⟩
  · intro key
    exact List.length_filter_le _ _
  · intro covered
    exact Nat.not_succ_le_zero 0 (covered (some 0) List.mem_cons_self)
  · intro same
    cases same
  · intro same
    cases same

#print axioms leftToInner
#print axioms removeLeft
#print axioms removeInner
#print axioms coverageOfInclusion
#print axioms activeBound
#print axioms filteredRewrites
#print axioms inactiveCounterexample

end JoinTrial
