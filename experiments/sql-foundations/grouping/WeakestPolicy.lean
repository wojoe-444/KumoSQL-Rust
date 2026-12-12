import NullProfiles

namespace HiddenKeys.Dependency.Guarded.Profiles

variable {width : Nat} {Output : Type}

abbrev Mask (width : Nat) := Fin width → Bool

def singletonPolicy (mask : Mask width) : Policy width := fun flags =>
  (List.finRange width).all fun slot => flags slot == mask slot

theorem singleton_iff (mask flags : Mask width) : singletonPolicy mask flags = true ↔ flags = mask := by
  simp [singletonPolicy, funext_iff]
  exact ⟨fun equal slot => equal slot (by simp [List.finRange, List.mem_ofFn]),
    fun equal slot _ => equal slot⟩

def restricts (strong weak : Policy width) := ∀ mask, strong mask = true → weak mask = true

variable (rules : Rules width) (visible hidden : Slots width)

def Safe (policy : Policy width) := findPair policy rules visible hidden = none

theorem safe_iff (policy : Policy width) (project : List Cell → Output) :
    Safe rules visible hidden policy ↔
      ∀ rows, legal policy rules rows → ResultEq visible hidden project rows :=
  decision _ _ _ _ _

theorem downward (strong weak : Policy width) (included : restricts strong weak)
    (safe : Safe rules visible hidden weak) : Safe rules visible hidden strong := by
  apply (safe_iff _ _ _ _ id).mpr
  intro rows allowed
  exact (safe_iff _ _ _ _ id).mp safe rows
    ⟨fun row inside => included _ (allowed.1 row inside), allowed.2⟩

def envelope : Policy width := fun mask =>
  (findPair (singletonPolicy mask) rules visible hidden).isNone

theorem individually (mask : Mask width) : envelope rules visible hidden mask = true ↔
    Safe rules visible hidden (singletonPolicy mask) := by
  simp [envelope, Safe]

theorem contains_safe (policy : Policy width) (safe : Safe rules visible hidden policy) :
    restricts policy (envelope rules visible hidden) := by
  intro mask admitted
  apply (individually _ _ _ _).mpr
  apply downward _ _ _ _ policy _ safe
  intro flags hit
  rwa [(singleton_iff _ _).mp hit]

def Weakest (policy : Policy width) := Safe rules visible hidden policy ∧
  ∀ other, Safe rules visible hidden other → restricts other policy

def conflict := findPair (envelope rules visible hidden) rules visible hidden

theorem synthesis : conflict rules visible hidden = none ↔
    ∃ policy, Weakest rules visible hidden policy := by
  constructor
  · exact fun clean => ⟨envelope rules visible hidden, clean, contains_safe _ _ _⟩
  · rintro ⟨policy, safe, greatest⟩
    apply downward _ _ _ (envelope rules visible hidden) policy _ safe
    intro mask member
    exact greatest _ ((individually _ _ _ _).mp member) mask ((singleton_iff _ _).mpr rfl)

theorem obstruction (pair : Pair width) (found : conflict rules visible hidden = some pair) :
    let first := profile (Prod.fst ∘ pair)
    let second := profile (Prod.snd ∘ pair)
    Safe rules visible hidden (singletonPolicy first) ∧
    Safe rules visible hidden (singletonPolicy second) ∧ first ≠ second ∧
    ∀ policy, Safe rules visible hidden policy → policy first = true → policy second ≠ true := by
  obtain ⟨allowed, fails⟩ := witness _ _ _ _ id pair found
  have left := (individually rules visible hidden _).mp (allowed.1 (Prod.fst ∘ pair) (by simp))
  have right := (individually rules visible hidden _).mp (allowed.1 (Prod.snd ∘ pair) (by simp))
  have excludes (policy : Policy width) (safe : Safe rules visible hidden policy)
      (one : policy (profile (Prod.fst ∘ pair)) = true)
      (two : policy (profile (Prod.snd ∘ pair)) = true) : False := by
    apply fails
    exact (safe_iff _ _ _ _ id).mp safe _ ⟨by simp [one, two], allowed.2⟩
  exact ⟨left, right, fun equal => excludes _ right ((singleton_iff _ _).mpr equal)
    ((singleton_iff _ _).mpr rfl), excludes⟩

private def conditional : Rules 2 := [([0], [0], [1])]

#guard (conflict conditional [0] [1]).isNone
#guard envelope conditional [0] [1] (fun _ => false)
#guard envelope conditional [0] [1] (fun _ => true)
#guard envelope conditional [0] [1] (fun slot => slot == 0)
#guard !envelope conditional [0] [1] (fun slot => slot == 1)
#guard (conflict (width := 1) [([0], [], [0])] [] [0]).isSome
#guard (conflict (width := 1) [([], [], [0])] [] [0]).isNone
#guard (conflict (width := 0) [] [] []).isNone

#print axioms contains_safe
#print axioms synthesis
#print axioms obstruction

end HiddenKeys.Dependency.Guarded.Profiles
