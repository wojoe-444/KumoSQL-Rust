import GuardedDependencies

namespace HiddenKeys.Dependency.Guarded.Profiles

variable {width : Nat} {Output : Type}

abbrev Policy (width : Nat) := (Fin width → Bool) → Bool
abbrev Pair (width : Nat) := Fin width → Cell × Cell

def profile (row : Row width) := fun slot => (row slot).isSome

def legal (policy : Policy width) (rules : Rules width) (rows : List (Row width)) :=
  (∀ row ∈ rows, policy (profile row) = true) ∧ admissible [] rules rows

def states : List (Cell × Cell) :=
  [(none, none), (none, some 0), (some 0, none), (some 0, some 0), (some 0, some 1)]

def pairs : (size : Nat) → List (Pair size)
  | 0 => [Fin.elim0]
  | size + 1 => states.flatMap fun head => (pairs size).map fun tail => Fin.cases head tail

theorem covers (pair : Pair width) (valid : ∀ slot, pair slot ∈ states) : pair ∈ pairs width := by
  induction width with
  | zero => exact List.mem_singleton.mpr (funext fun slot => Fin.elim0 slot)
  | succ size ih =>
    apply List.mem_flatMap.mpr
    refine ⟨pair 0, valid 0, List.mem_map.mpr ⟨fun slot => pair slot.succ,
      ih _ (fun slot => valid slot.succ), ?_⟩⟩
    funext slot
    exact Fin.cases rfl (fun _ => rfl) slot

def encode : Cell → Cell → Cell × Cell
  | none, none => (none, none)
  | none, some _ => (none, some 0)
  | some _, none => (some 0, none)
  | some first, some second => if first = second then (some 0, some 0) else (some 0, some 1)

theorem encoded (first second : Cell) :
    encode first second ∈ states ∧ (encode first second).1.isSome = first.isSome ∧
    (encode first second).2.isSome = second.isSome ∧
    ((encode first second).1 = (encode first second).2 ↔ first = second) := by
  cases first <;> cases second <;> simp [encode, states]
  split <;> simp_all

def test (policy : Policy width) (rules : Rules width) (visible hidden : Slots width)
    (first second : Row width) : Bool :=
  policy (profile first) && policy (profile second) &&
    (rules.all fun rule => decide ((rule.1.all (profile first) = true) →
      (rule.1.all (profile second) = true) → rule.2.1.map first = rule.2.1.map second →
      rule.2.2.map first = rule.2.2.map second)) &&
    decide (visible.map first = visible.map second) && decide (hidden.map first ≠ hidden.map second)

theorem test_iff (policy : Policy width) (rules : Rules width) (visible hidden : Slots width)
    (first second : Row width) : test policy rules visible hidden first second = true ↔
    (((policy (profile first) = true ∧ policy (profile second) = true) ∧
      ∀ rule ∈ rules, present rule.1 first → present rule.1 second →
        rule.2.1.map first = rule.2.1.map second → rule.2.2.map first = rule.2.2.map second) ∧
      visible.map first = visible.map second) ∧ hidden.map first ≠ hidden.map second := by
  simp only [test, Bool.and_eq_true, List.all_eq_true, decide_eq_true_eq, present, profile,
    Option.isSome_iff_ne_none]

def findPair (policy : Policy width) (rules : Rules width) (visible hidden : Slots width) :=
  (pairs width).find? fun pair => test policy rules visible hidden (Prod.fst ∘ pair) (Prod.snd ∘ pair)

theorem tested (policy : Policy width) (rules : Rules width) (visible hidden : Slots width)
    (project : List Cell → Output) (pair : Pair width)
    (passed : test policy rules visible hidden (Prod.fst ∘ pair) (Prod.snd ∘ pair) = true) :
    legal policy rules [Prod.fst ∘ pair, Prod.snd ∘ pair] ∧
    ¬ ResultEq visible hidden project [Prod.fst ∘ pair, Prod.snd ∘ pair] := by
  obtain ⟨⟨⟨⟨left, right⟩, holds⟩, same⟩, different⟩ := (test_iff _ _ _ _ _ _).mp passed
  refine ⟨⟨?_, ?_, ?_⟩, ?_⟩
  · simp [left, right]
  · simp [present]
  · intro rule member first inside second next
    simp only [List.mem_cons, List.not_mem_nil, or_false] at inside next
    rcases inside with rfl | rfl <;> rcases next with rfl | rfl
    · exact fun _ _ _ => rfl
    · exact holds rule member
    · exact fun one two equal => (holds rule member two one equal.symm).symm
    · exact fun _ _ _ => rfl
  · exact fun agree => different ((result_iff _ _ _ _).mp agree
      (Prod.fst ∘ pair) (by simp) (Prod.snd ∘ pair) (by simp) same)

theorem witness (policy : Policy width) (rules : Rules width) (visible hidden : Slots width)
    (project : List Cell → Output) (pair : Pair width)
    (found : findPair policy rules visible hidden = some pair) :
    legal policy rules [Prod.fst ∘ pair, Prod.snd ∘ pair] ∧
    ¬ ResultEq visible hidden project [Prod.fst ∘ pair, Prod.snd ∘ pair] :=
  let passed := List.find?_some found
  tested policy rules visible hidden project pair passed

theorem decision (policy : Policy width) (rules : Rules width) (visible hidden : Slots width)
    (project : List Cell → Output) : findPair policy rules visible hidden = none ↔
      ∀ rows, legal policy rules rows → ResultEq visible hidden project rows := by
  constructor
  · intro clean rows allowed
    apply (result_iff _ _ _ _).mpr
    intro first inside second next same
    apply Classical.byContradiction
    intro different
    let pair := fun slot => encode (first slot) (second slot)
    have member := covers pair (fun slot => (encoded _ _).1)
    have left : profile (Prod.fst ∘ pair) = profile first := funext fun _ => (encoded _ _).2.1
    have right : profile (Prod.snd ∘ pair) = profile second := funext fun _ => (encoded _ _).2.2.1
    have transport (slots : Slots width) : slots.map (Prod.fst ∘ pair) = slots.map (Prod.snd ∘ pair) ↔
        slots.map first = slots.map second := by
      simp only [List.map_inj_left, Function.comp_apply, pair, (encoded _ _).2.2.2]
    have fail := List.find?_eq_none.mp clean pair member
    apply fail
    simp only [test, Bool.and_eq_true, List.all_eq_true, decide_eq_true_eq, left, right, ne_eq, transport]
    refine ⟨⟨⟨⟨allowed.1 _ inside, allowed.1 _ next⟩, ?_⟩, same⟩, different⟩
    intro rule hit
    simpa only [profile, Option.isSome_iff_ne_none, present] using
      allowed.2.2 rule hit first inside second next
  · intro universal
    cases found : findPair policy rules visible hidden with
    | none => rfl
    | some pair =>
      obtain ⟨valid, fails⟩ := witness _ _ _ _ project pair found
      exact False.elim (fails (universal _ valid))

private def guarded : Rules 2 := [([0], [0], [1])]

#guard (findPair (fun flags => !flags 1 || flags 0) guarded [0] [1]).isNone
#guard (findPair (fun _ => true) guarded [0] [1]).isSome
#guard (findPair (fun flags => flags 1 && !flags 0) guarded [0] [1]).isSome
#guard (findPair (fun _ => false) guarded [0] [1]).isNone
#guard (findPair (width := 0) (fun _ => true) [] [] []).isNone

private def mixed : Policy 5 := fun flags =>
  !flags 0 && flags 1 && (flags 2 != flags 3) && flags 4

private def separating := (pairs 5).filter fun pair =>
  test mixed [([2], [1], [4]), ([3], [1], [4])] [0, 1] [4] (Prod.fst ∘ pair) (Prod.snd ∘ pair)

#guard separating.length == 2
#guard separating.all fun pair => states.all fun state => (List.ofFn pair).contains state

#print axioms covers
#print axioms encoded
#print axioms witness
#print axioms decision

end HiddenKeys.Dependency.Guarded.Profiles
