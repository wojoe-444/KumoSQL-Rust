import WeakestPolicy

namespace HiddenKeys.Dependency.Guarded.Profiles.Graph

variable {width : Nat}

def allowed (policy : Policy width) (pair : Pair width) :=
  policy (profile (Prod.fst ∘ pair)) && policy (profile (Prod.snd ∘ pair))

def edges (rules : Rules width) (visible hidden : Slots width) :=
  (pairs width).filter fun pair =>
    test (fun _ => true) rules visible hidden (Prod.fst ∘ pair) (Prod.snd ∘ pair)

def loops (graph : List (Pair width)) := graph.filter fun pair =>
  singletonPolicy (profile (Prod.fst ∘ pair)) (profile (Prod.snd ∘ pair))

def candidate (diagonal : List (Pair width)) : Policy width := fun mask =>
  (diagonal.find? (allowed (singletonPolicy mask))).isNone

def solve (graph : List (Pair width)) :=
  let diagonal := loops graph
  graph.find? (allowed (candidate diagonal))

theorem reuse (rules : Rules width) (visible hidden : Slots width) (policy : Policy width) :
    (edges rules visible hidden).find? (allowed policy) = findPair policy rules visible hidden := by
  rw [edges, List.find?_filter, findPair]
  congr 1
  funext pair
  apply Bool.eq_iff_iff.mpr
  simp only [decide_eq_true_eq, allowed, test, Bool.and_eq_true, true_and]
  exact ⟨fun ⟨⟨⟨holds, same⟩, different⟩, yes⟩ => ⟨⟨⟨yes, holds⟩, same⟩, different⟩,
    fun ⟨⟨⟨yes, holds⟩, same⟩, different⟩ => ⟨⟨⟨holds, same⟩, different⟩, yes⟩⟩

theorem prune (graph : List (Pair width)) (mask : Mask width) :
    (loops graph).find? (allowed (singletonPolicy mask)) =
      graph.find? (allowed (singletonPolicy mask)) := by
  rw [loops, List.find?_filter]
  congr 1
  funext pair
  apply Bool.eq_iff_iff.mpr
  simp only [decide_eq_true_eq, allowed, Bool.and_eq_true, singleton_iff]
  exact ⟨And.right, fun hit => ⟨hit.2.trans hit.1.symm, hit⟩⟩

theorem synthesized (rules : Rules width) (visible hidden : Slots width) :
    candidate (loops (edges rules visible hidden)) = envelope rules visible hidden := by
  funext mask
  rw [candidate, prune, reuse]
  rfl

theorem exact_witness (rules : Rules width) (visible hidden : Slots width) :
    solve (edges rules visible hidden) = conflict rules visible hidden := by
  simp only [solve, synthesized, reuse, conflict]

#print axioms reuse
#print axioms prune
#print axioms synthesized
#print axioms exact_witness

end HiddenKeys.Dependency.Guarded.Profiles.Graph
