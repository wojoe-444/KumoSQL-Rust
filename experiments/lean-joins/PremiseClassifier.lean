import Join

/-!
The 16 premise subsets × 2 ON scopes × 3 rewrites of `join_premise_lab`.
Sufficiency quantifies over all finite inputs in `Join`, not just the miner's
bounded bags. This is not necessity on an individual database (e.g. duplicates
on unreferenced keys need not matter), or a result about arbitrary SQL.
-/

namespace JoinTrial.PremiseClassifier

inductive Scope where
  | all | active

def Scope.eligible : Scope → List Parent → List Parent
  | .all => id
  | .active => activeParents

inductive Rewrite where
  | leftToInner | removeLeft | removeInner

/-- A false flag leaves the fact unrestricted; both inclusions skip NULL children. -/
structure Premises where
  unique : Bool
  nonNull : Bool
  included : Bool
  filtered : Bool

def Premises.Hold (facts : Premises) (children : List Key) (parents : List Parent) : Prop :=
  (facts.unique → ParentUnique parents) ∧
  (facts.nonNull → ChildNotNull children) ∧
  (facts.included → Inclusion children parents) ∧
  (facts.filtered → Inclusion children (activeParents parents))

def Preserves (scope : Scope) (rewrite : Rewrite) (children : List Key)
    (parents : List Parent) : Prop :=
  let left := childOnly (leftJoin children (scope.eligible parents))
  let inner := childOnly (innerJoin children (scope.eligible parents))
  match rewrite with
  | .leftToInner => List.Perm left inner
  | .removeLeft => List.Perm left children
  | .removeInner => List.Perm inner children

def Sufficient (facts : Premises) (scope : Scope) (rewrite : Rewrite) : Prop :=
  ∀ children parents, facts.Hold children parents → Preserves scope rewrite children parents

def Premises.covers (facts : Premises) (scope : Scope) : Bool :=
  facts.nonNull && match scope with
    | .all => facts.included || facts.filtered
    | .active => facts.filtered

def classify (facts : Premises) (scope : Scope) : Rewrite → Bool
  | .leftToInner => facts.covers scope
  | .removeLeft => facts.unique
  | .removeInner => facts.unique && facts.covers scope

variable {facts : Premises} {scope : Scope} {rewrite : Rewrite}
  {children : List Key} {parents : List Parent}

private theorem coverage (holds : facts.Hold children parents) (enough : facts.covers scope) :
    Covered children (scope.eligible parents) := by
  obtain ⟨_, nonNull, included, filtered⟩ := holds
  simp only [Premises.covers, Bool.and_eq_true] at enough
  obtain ⟨nonnullFlag, inclusionFlag⟩ := enough
  apply coverageOfInclusion (nonNull nonnullFlag)
  cases scope with
  | active => exact filtered inclusionFlag
  | all =>
    simp only [Bool.or_eq_true] at inclusionFlag
    rcases inclusionFlag with direct | viaActive
    · exact included direct
    · intro key mem
      obtain ⟨parent, present, same⟩ := filtered viaActive key mem
      exact ⟨parent, (List.mem_filter.mp present).1, same⟩

private theorem bound (unique : ParentUnique parents) (scope : Scope) :
    AtMostOne children (scope.eligible parents) := by
  cases scope with
  | active => exact activeBound unique
  | all =>
    intro child _
    cases child with
    | some key => exact unique key
    | none =>
      have empty : hits none parents = [] := by
        apply List.filter_eq_nil_iff.mpr
        intro parent _
        simp [sqlEq]
      simp [Scope.eligible, empty]

theorem sound (accepted : classify facts scope rewrite) : Sufficient facts scope rewrite := by
  intro children parents holds
  cases rewrite with
  | leftToInner =>
    exact List.Perm.of_eq (congrArg childOnly (leftToInner (coverage holds accepted)))
  | removeLeft => exact List.Perm.of_eq (removeLeft (bound (holds.1 accepted) scope))
  | removeInner =>
    simp only [classify, Bool.and_eq_true] at accepted
    exact List.Perm.of_eq (removeInner fun child mem => Nat.le_antisymm
      (bound (holds.1 accepted.1) scope child mem) (coverage holds accepted.2 child mem))

/-- Four concrete databases, each with one child and at most two parents. -/
inductive Basis : Key → List Parent → Prop where
  | nullChild : Basis none []
  | orphan : Basis (some 0) []
  | inactive : Basis (some 0) [⟨some 0, false⟩]
  | duplicate : Basis (some 0) [⟨some 0, true⟩, ⟨some 0, true⟩]

def Refuted (facts : Premises) (scope : Scope) (rewrite : Rewrite) : Prop :=
  ∃ child parents, Basis child parents ∧ facts.Hold [child] parents ∧
    ¬ Preserves scope rewrite [child] parents

private theorem missing (failure : facts.covers scope = false) :
    ∃ child parents, Basis child parents ∧ facts.Hold [child] parents ∧
      hits child (scope.eligible parents) = [] := by
  cases flag : facts.nonNull with
  | false =>
    refine ⟨_, _, .nullChild, ?_, by cases scope <;> rfl⟩
    simp [Premises.Hold, flag, ParentUnique, hits, Inclusion]
  | true =>
    cases scope with
    | all =>
      simp [Premises.covers, flag] at failure
      refine ⟨_, _, .orphan, ?_, rfl⟩
      simp [Premises.Hold, failure.1, failure.2, ParentUnique, hits, ChildNotNull]
    | active =>
      simp [Premises.covers, flag] at failure
      refine ⟨_, _, .inactive, ?_, rfl⟩
      have unique : ParentUnique [⟨some 0, false⟩] := fun _ => List.length_filter_le _ _
      simp [Premises.Hold, failure, unique, ChildNotNull, Inclusion]

private theorem missingRefutes (failure : facts.covers scope = false) :
    Refuted facts scope .leftToInner ∧ Refuted facts scope .removeInner := by
  obtain ⟨child, parents, sample, holds, miss⟩ := missing failure
  constructor <;> refine ⟨child, parents, sample, holds, ?_⟩ <;>
    simp [Preserves, childOnly, leftJoin, innerJoin, leftRows, innerRows, miss]

private theorem duplicateRefutes (failure : facts.unique = false) (scope : Scope) :
    Refuted facts scope .removeLeft ∧ Refuted facts scope .removeInner := by
  have holds : facts.Hold [some 0] [⟨some 0, true⟩, ⟨some 0, true⟩] := by
    simp [Premises.Hold, failure, ChildNotNull, Inclusion, activeParents]
  constructor <;> refine ⟨_, _, .duplicate, holds, fun same => ?_⟩ <;>
    cases scope <;> exact (by decide : 2 ≠ 1) same.length_eq

theorem counterexample (rejected : classify facts scope rewrite = false) :
    Refuted facts scope rewrite := by
  cases rewrite with
  | leftToInner => exact (missingRefutes rejected).1
  | removeLeft => exact (duplicateRefutes rejected scope).1
  | removeInner =>
    cases flag : facts.unique with
    | false => exact (duplicateRefutes flag scope).2
    | true => exact (missingRefutes (by simpa [classify, flag] using rejected)).2

theorem classify_iff (facts : Premises) (scope : Scope) (rewrite : Rewrite) :
    classify facts scope rewrite = true ↔ Sufficient facts scope rewrite := by
  refine ⟨sound, fun sufficient => ?_⟩
  cases verdict : classify facts scope rewrite with
  | true => rfl
  | false =>
    obtain ⟨child, parents, _, holds, differs⟩ := counterexample verdict
    exact False.elim (differs (sufficient [child] parents holds))

#print axioms counterexample
#print axioms classify_iff

end JoinTrial.PremiseClassifier
