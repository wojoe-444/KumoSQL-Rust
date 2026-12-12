import StarDecisionContracts

namespace JoinTrial.StarDecision.Examples

def replay {arity : Nat} (facts : Contract arity) (first second : Plan arity) :=
  (counterexample facts first second).map fun db =>
    (db.children, List.ofFn fun idx => (db.tables idx).map Parent.key,
      run db.tables db.children first, run db.tables db.children second)

def twice : Plan 1 := [(.inner, 0), (.inner, 0)]
def once : Plan 1 := [(.inner, 0)]
def padded : Plan 1 := [(.left, 0)]
def absent : Plan 2 := [(.anti, 0), (.anti, 1)]
def impossible : Plan 2 := [(.semi, 0), (.anti, 0)]

example : Equivalent [] ([] : Plan 0) [] := (equivalent_iff _ _ _).mp (by decide)

example : Equivalent [] ([(.inner, 0), (.left, 1), (.left, 0)] : Plan 2)
    [(.inner, 0), (.inner, 0), (.left, 1)] := (equivalent_iff _ _ _).mp (by decide)

example : Equivalent [] ([(.left, 0), (.anti, 0)] : Plan 1) [(.anti, 0)] :=
  (equivalent_iff _ _ _).mp (by decide)

example : Equivalent [] impossible [(.inner, 1), (.anti, 1)] :=
  (equivalent_iff _ _ _).mp (by decide)

example : Equivalent [.unique 0] twice once := (equivalent_iff _ _ _).mp (by decide)

example : ¬ Equivalent [] twice once := by rw [← equivalent_iff]; decide

example : Equivalent [.nonNull, .included 0] once padded :=
  (equivalent_iff _ _ _).mp (by decide)

def redundant : Contract 2 := [.included 1, .unique 1, .nonNull, .included 1]

example : ∃ basis ∈ minimalContracts absent impossible, basis ⊆ redundant :=
  (sufficient_iff_contains _ _ _).mp ((equivalent_iff _ _ _).mp (by decide))

example : ¬ ∃ facts, Equivalent facts impossible [] :=
  (minimalContracts_empty_iff _ _).mp (by decide)

example : minimalContracts ([] : Plan 0) [] = [[]] :=
  (unconditional_iff _ _).mp ((equivalent_iff _ _ _).mp (by decide))

#guard (minimalContracts absent impossible).filter (fun basis => decide (basis ⊆ redundant)) ==
  [[.nonNull, .included 1]]
#guard run (allOnes 2).tables (allOnes 2).children impossible == []
#guard run (allOnes 2).tables (allOnes 2).children [] == [some 0]

#guard replay [] twice once == some ([some 0], [[some 0, some 0]],
  [some 0, some 0, some 0, some 0], [some 0, some 0])
#guard replay [.included 0] once padded == some ([none], [[]], [], [none])
#guard replay [.nonNull] once padded == some ([some 0], [[]], [], [some 0])
#guard replay [.nonNull, .included 0] once padded == none
#guard minimalContracts once [] == [[.nonNull, .included 0, .unique 0]]
#guard minimalContracts absent impossible == [[.nonNull, .included 1], [.nonNull, .included 0]]
#guard minimalContracts impossible [] == []
#guard minimalContracts once once == [[]]
#guard run (arity := 1) (fun _ => [⟨none, true⟩, ⟨some 1, false⟩, ⟨some 1, true⟩])
  [some 1, none, some 2, some 1] padded == [some 1, some 1, none, some 2, some 1, some 1]
#guard equivalent [] (List.replicate 100 (Kind.inner, (0 : Fin 1)))
  ((.inner, 0) :: List.replicate 99 (.left, 0))

#eval replay [] twice once
#eval replay [.included 0] once padded
#eval replay [.nonNull] once padded
#eval minimalContracts absent impossible

end JoinTrial.StarDecision.Examples
