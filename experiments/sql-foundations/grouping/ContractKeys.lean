import ClosurePolicy

namespace HiddenKeys.Dependency.Guarded.Profiles.ContractKeys

variable {width : Nat} (policy : Policy width) (rules : Rules width)
  (visible hidden : Slots width) {Output : Type} (project : List Cell → Output)

def grouped (slots : Slots width) (rows : List (Row width)) :=
  (dedup (rows.map fun row => (visible.map row, slots.map row))).map fun key => project key.1

private theorem flatten (slots : Slots width) (rows : List (Row width)) :
    (dedup (rows.map fun row => (visible ++ slots).map row)).map
      (fun key => project (key.take visible.length)) = grouped visible project slots rows := by
  unfold grouped
  induction rows with
  | nil => rfl
  | cons row rest ih =>
    have hit : (visible ++ slots).map row ∈ rest.map (fun other => (visible ++ slots).map other) ↔
        (visible.map row, slots.map row) ∈ rest.map (fun other => (visible.map other, slots.map other)) := by
      simp only [List.mem_map, Prod.mk.injEq, List.map_inj_left, List.mem_append]
      grind
    simp only [List.map_cons, dedup, hit]
    split
    · exact ih
    · simp only [List.map_cons, ih]
      simp

private theorem original (kept : Slots width) (inside : kept ⊆ hidden) (rows : List (Row width)) :
    (dedup (rows.map fun row => ((visible ++ kept).map row, hidden.map row))).map
      (fun key => project (key.1.take visible.length)) = grouped visible project hidden rows := by
  unfold grouped
  induction rows with
  | nil => rfl
  | cons row rest ih =>
    have hit : ((visible ++ kept).map row, hidden.map row) ∈
        rest.map (fun other => ((visible ++ kept).map other, hidden.map other)) ↔
        (visible.map row, hidden.map row) ∈ rest.map (fun other => (visible.map other, hidden.map other)) := by
      simp only [List.mem_map, Prod.mk.injEq, List.map_inj_left, List.mem_append]
      have subset : ∀ slot ∈ kept, slot ∈ hidden := fun _ member => inside member
      grind
    simp only [List.map_cons, dedup, hit]
    split
    · exact ih
    · simp only [List.map_cons, ih]
      simp

theorem fixed_key (kept : Slots width) (inside : kept ⊆ hidden) (rows : List (Row width)) :
    ResultEq (visible ++ kept) hidden (fun key => project (key.take visible.length)) rows ↔
      List.Perm (grouped visible project hidden rows) (grouped visible project kept rows) := by
  unfold ResultEq Agree
  rw [List.map_map, List.map_map]
  simp only [Function.comp_def, original visible hidden project kept inside rows, flatten]

def preserves (kept : Slots width) :=
  ∀ rows, legal policy rules rows → ResultEq (visible ++ kept) hidden
    (fun key => project (key.take visible.length)) rows

def safe (kept : Slots width) := Closure.accepts rules (visible ++ kept) hidden policy

theorem safe_iff (kept : Slots width) :
    safe policy rules visible hidden kept = true ↔ preserves policy rules visible hidden project kept :=
  Closure.accepts_iff _ _ _ _ _

theorem monotone {smaller larger : Slots width} (inside : smaller ⊆ larger)
    (good : preserves policy rules visible hidden project smaller) :
    preserves policy rules visible hidden project larger := by
  intro rows valid
  apply (result_iff ..).mpr
  intro first member second next same
  apply (result_iff ..).mp (good rows valid) first member second next
  rw [List.map_inj_left] at same ⊢
  intro slot hit
  apply same
  exact List.mem_append.mpr ((List.mem_append.mp hit).imp_right (fun found => inside found))

def dropSlot (kept : Slots width) (slot : Fin width) := kept.filter (· != slot)

def candidates := (List.finRange width).filter (fun slot => decide (slot ∈ hidden))

theorem normalized (slot : Fin width) : slot ∈ candidates hidden ↔ slot ∈ hidden := by
  have member : slot ∈ List.finRange width := List.mem_ofFn.mpr ⟨slot, rfl⟩
  simp [candidates, member]

def discover := (Retained.choices (candidates hidden)).filter fun kept =>
  safe policy rules visible hidden kept && kept.all fun slot =>
    !safe policy rules visible hidden (dropSlot kept slot)

theorem exact_keys (kept : Slots width) :
    kept ∈ discover policy rules visible hidden ↔ kept.Sublist (candidates hidden) ∧
      preserves policy rules visible hidden project kept ∧
      ∀ smaller : Slots width, smaller ⊆ kept → preserves policy rules visible hidden project smaller →
        kept ⊆ smaller := by
  have negated (value : Bool) : (!value) = true ↔ ¬ value = true := by cases value <;> decide
  simp only [discover, List.mem_filter, Retained.choices_iff, Bool.and_eq_true,
    List.all_eq_true, negated, safe_iff policy rules visible hidden project]
  constructor
  · rintro ⟨sub, good, needed⟩
    refine ⟨sub, good, ?_⟩
    intro smaller inside valid slot hit
    apply Classical.byContradiction
    intro missing
    apply needed slot hit
    apply monotone policy rules visible hidden project _ valid
    intro other found
    have distinct : other ≠ slot := by rintro rfl; contradiction
    simp [dropSlot, inside found, distinct]
  · rintro ⟨sub, good, minimal⟩
    refine ⟨sub, good, ?_⟩
    intro slot hit valid
    have absurd := minimal _ (List.filter_sublist.subset) valid hit
    simp at absurd

private def shrink : Slots width → Slots width → Slots width
  | [], kept => kept
  | slot :: rest, kept =>
    let reduced := dropSlot kept slot
    shrink rest (if safe policy rules visible hidden reduced then reduced else kept)

def greedy := shrink policy rules visible hidden (candidates hidden) (candidates hidden)

private theorem shrink_spec (pending kept : Slots width)
    (canonical : kept.Sublist (candidates hidden))
    (good : preserves policy rules visible hidden project kept)
    (remaining : ∀ smaller : Slots width, smaller ⊆ kept →
      preserves policy rules visible hidden project smaller →
      ∀ slot ∈ kept, slot ∉ smaller → slot ∈ pending) :
    shrink policy rules visible hidden pending kept ∈ discover policy rules visible hidden := by
  induction pending generalizing kept with
  | nil =>
    apply (exact_keys policy rules visible hidden project kept).mpr
    refine ⟨canonical, good, ?_⟩
    intro smaller inside valid slot member
    exact Classical.byContradiction fun missing => List.not_mem_nil (remaining smaller inside valid slot member missing)
  | cons slot rest ih =>
    rw [shrink]
    split
    · rename_i allowed
      have sub : (dropSlot kept slot).Sublist kept := List.filter_sublist
      apply ih _ (sub.trans canonical) ((safe_iff ..).mp allowed)
      intro smaller inside valid other member missing
      have hit := remaining smaller (fun _ found => sub.subset (inside found)) valid other (sub.subset member) missing
      exact (List.mem_cons.mp hit).resolve_left (by intro same; subst other; simp [dropSlot] at member)
    · rename_i denied
      apply ih kept canonical good
      intro smaller inside valid other member missing
      apply (List.mem_cons.mp (remaining smaller inside valid other member missing)).resolve_left
      intro same
      subst other
      apply denied
      apply (safe_iff policy rules visible hidden project _).mpr
      apply monotone policy rules visible hidden project _ valid
      intro candidate found
      have different : candidate ≠ slot := by rintro rfl; contradiction
      simp [dropSlot, inside found, different]

def orderedGreedy (order : Slots width) := shrink policy rules visible hidden order (candidates hidden)

theorem ordered_mem (order : Slots width) (perm : order.Perm (candidates hidden)) :
    orderedGreedy policy rules visible hidden order ∈ discover policy rules visible hidden := by
  apply shrink_spec policy rules visible hidden id _ _ (List.Sublist.refl _)
  · intro rows _
    apply (result_iff ..).mpr
    intro first _ second _ same
    rw [List.map_inj_left] at same ⊢
    intro slot member
    exact same slot (List.mem_append_right _ ((normalized hidden slot).mpr member))
  · exact fun _ _ _ _ member _ => perm.mem_iff.mpr member

theorem greedy_mem : greedy policy rules visible hidden ∈ discover policy rules visible hidden :=
  ordered_mem policy rules visible hidden _ (.refl _)

private theorem shrink_subset (pending kept : Slots width) :
    shrink policy rules visible hidden pending kept ⊆ kept := by
  induction pending generalizing kept with
  | nil => exact List.Subset.refl _
  | cons slot rest ih =>
    rw [shrink]
    split
    · intro other member
      exact (List.mem_filter.mp (ih (dropSlot kept slot) member)).1
    · exact ih kept

private theorem shrink_first (earlier later kept alternative : Slots width) (slot : Fin width)
    (inside : alternative ⊆ kept) (good : preserves policy rules visible hidden project alternative)
    (prior : ∀ other ∈ earlier, other ∈ alternative →
      other ∈ shrink policy rules visible hidden (earlier ++ slot :: later) kept)
    (retained : slot ∈ shrink policy rules visible hidden (earlier ++ slot :: later) kept) :
    slot ∈ alternative := by
  induction earlier generalizing kept with
  | nil =>
    apply Classical.byContradiction
    intro missing
    have smaller : alternative ⊆ dropSlot kept slot := by
      intro other member
      have different : other ≠ slot := by rintro rfl; contradiction
      simp [dropSlot, inside member, different]
    have allowed := (safe_iff policy rules visible hidden project _).mpr
      (monotone policy rules visible hidden project smaller good)
    simp only [List.nil_append, shrink, allowed, if_true] at retained
    have impossible := shrink_subset policy rules visible hidden later (dropSlot kept slot) retained
    simp [dropSlot] at impossible
  | cons first rest ih =>
    simp only [List.cons_append, shrink] at prior retained
    split at retained <;> rename_i decision <;> simp only [decision, if_true] at prior
    · refine ih (dropSlot kept first) ?_ (fun other member => prior other (by simp [member])) retained
      intro other member
      have different : other ≠ first := by
        rintro rfl
        have impossible := shrink_subset policy rules visible hidden (rest ++ slot :: later)
          (dropSlot kept other) (prior other List.mem_cons_self member)
        simp [dropSlot] at impossible
      simp [dropSlot, inside member, different]
    · exact ih kept inside (fun other member => prior other (by simp [member])) retained

theorem absence_first (earlier later alternative : Slots width) (slot : Fin width)
    (inside : alternative ⊆ hidden) (good : preserves policy rules visible hidden project alternative)
    (prior : ∀ other ∈ earlier, other ∈ alternative →
      other ∈ orderedGreedy policy rules visible hidden (earlier ++ slot :: later))
    (retained : slot ∈ orderedGreedy policy rules visible hidden (earlier ++ slot :: later)) :
    slot ∈ alternative :=
  shrink_first policy rules visible hidden project earlier later (candidates hidden) alternative slot
    (fun other member => (normalized hidden other).mpr (inside member)) good prior retained

def mandatory := (candidates hidden).filter fun slot =>
  !safe policy rules visible hidden (dropSlot (candidates hidden) slot)

theorem mandatory_iff (slot : Fin width) : slot ∈ mandatory policy rules visible hidden ↔
    ∀ kept ∈ discover policy rules visible hidden, slot ∈ kept := by
  rw [mandatory, List.mem_filter]
  constructor
  · rintro ⟨_, unsafeKey⟩ kept chosen
    obtain ⟨sub, good, _⟩ := (exact_keys policy rules visible hidden id kept).mp chosen
    apply Classical.byContradiction
    intro missing
    have inside : kept ⊆ dropSlot (candidates hidden) slot := by
      intro other found
      have different : other ≠ slot := by rintro rfl; contradiction
      simp [dropSlot, sub.subset found, different]
    have allowed := (safe_iff policy rules visible hidden id _).mpr
      (monotone policy rules visible hidden id inside good)
    simp [allowed] at unsafeKey
  · intro required
    have chosen := greedy_mem policy rules visible hidden
    refine ⟨((exact_keys policy rules visible hidden id _).mp chosen).1.subset (required _ chosen), ?_⟩
    let reduced := dropSlot (candidates hidden) slot
    change (!safe policy rules visible hidden reduced) = true
    cases allowed : safe policy rules visible hidden reduced with
    | false => rfl
    | true =>
      have witness := shrink_spec policy rules visible hidden id reduced reduced List.filter_sublist
        ((safe_iff ..).mp allowed) (fun _ _ _ _ member _ => member)
      have impossible := shrink_subset policy rules visible hidden reduced reduced (required _ witness)
      simp [reduced, dropSlot] at impossible

theorem deletion (kept : Slots width) (chosen : kept ∈ discover policy rules visible hidden)
    (slot : Fin width) (hit : slot ∈ kept) :
    ∃ pair, Closure.explain rules (visible ++ dropSlot kept slot) hidden policy = some pair ∧
      legal policy rules [Prod.fst ∘ pair, Prod.snd ∘ pair] ∧
      ¬ ResultEq (visible ++ dropSlot kept slot) hidden (fun key => project (key.take visible.length))
        [Prod.fst ∘ pair, Prod.snd ∘ pair] := by
  cases found : Closure.explain rules (visible ++ dropSlot kept slot) hidden policy with
  | some pair => exact ⟨pair, rfl, Closure.explains _ _ _ _ _ _ found⟩
  | none =>
    have valid : preserves policy rules visible hidden project (dropSlot kept slot) :=
      (Closure.accepts_iff ..).mp ((Closure.absent ..).mp found)
    have minimal := ((exact_keys policy rules visible hidden project kept).mp chosen).2.2
    have absurd := minimal _ (List.filter_sublist.subset) valid hit
    simp at absurd

private theorem distinct (size : Nat) : (List.finRange size).Nodup := by
  induction size with
  | zero => decide
  | succ size ih =>
    rw [List.finRange_succ, List.nodup_cons]
    constructor
    · simp
      intro slot _ equal
      exact Nat.succ_ne_zero slot.val (congrArg Fin.val equal)
    · simpa [List.Nodup, List.pairwise_map] using ih

private theorem full_sublist {target kept : Slots width} (sub : target.Sublist kept)
    (unique : kept.Nodup) (inside : kept ⊆ target) : kept = target := by
  induction sub with
  | slnil => rfl
  | cons slot sub _ =>
    exact False.elim ((List.nodup_cons.mp unique).1 (sub.subset (inside List.mem_cons_self)))
  | cons₂ slot sub ih =>
    congr 1
    apply ih (List.nodup_cons.mp unique).2
    intro other member
    apply (List.mem_cons.mp (inside (List.mem_cons_of_mem slot member))).resolve_left
    rintro rfl
    exact (List.nodup_cons.mp unique).1 member

private theorem prioritize (target : Slots width)
    (chosen : target ∈ discover policy rules visible hidden)
    (outside suffix kept : Slots width) (sub : target.Sublist kept) (unique : kept.Nodup)
    (avoid : ∀ slot ∈ outside, slot ∉ target)
    (cover : ∀ slot ∈ kept, slot ∉ target → slot ∈ outside) :
    shrink policy rules visible hidden (outside ++ suffix) kept = target := by
  obtain ⟨_, good, minimal⟩ := (exact_keys policy rules visible hidden id target).mp chosen
  induction outside generalizing kept with
  | nil =>
    have equal : kept = target := full_sublist sub unique (by
      intro slot hit
      exact Classical.byContradiction fun missing => List.not_mem_nil (cover slot hit missing))
    subst kept
    rw [List.nil_append]
    clear sub unique avoid cover
    induction suffix with
    | nil => rfl
    | cons slot rest ih =>
      rw [shrink]
      split
      · rename_i allowed
        have needed := minimal _ List.filter_sublist.subset ((safe_iff ..).mp allowed)
        have same : dropSlot target slot = target := List.filter_eq_self.mpr (by
          intro other hit
          exact (List.mem_filter.mp (needed hit)).2)
        rw [same, ih]
      · exact ih
  | cons slot rest ih =>
    have absent := avoid slot List.mem_cons_self
    have retained : target.Sublist (dropSlot kept slot) := by
      have unchanged : dropSlot target slot = target := List.filter_eq_self.mpr (by
        intro other hit
        have different : other ≠ slot := by rintro rfl; contradiction
        simp [different])
      exact unchanged ▸ (show (dropSlot target slot).Sublist (dropSlot kept slot) from sub.filter _)
    have allowed := (safe_iff policy rules visible hidden id _).mpr
      (monotone policy rules visible hidden id retained.subset good)
    rw [List.cons_append, shrink, if_pos allowed]
    apply ih _ retained (List.filter_sublist.nodup unique)
    · exact fun other hit => avoid other (List.mem_cons_of_mem slot hit)
    · intro other hit missing
      obtain ⟨member, different⟩ := List.mem_filter.mp hit
      exact (List.mem_cons.mp (cover other member missing)).resolve_left (by simpa using different)

theorem reachable (target : Slots width) : target ∈ discover policy rules visible hidden ↔
    ∃ order, List.Perm order (candidates hidden) ∧ orderedGreedy policy rules visible hidden order = target := by
  constructor
  · intro chosen
    refine ⟨_, List.filter_append_perm (fun slot => decide (slot ∉ target)) (candidates hidden), ?_⟩
    apply prioritize policy rules visible hidden target chosen _ _ _
      ((exact_keys policy rules visible hidden id target).mp chosen).1 ((distinct width).filter _)
    · intro slot hit
      exact of_decide_eq_true (List.mem_filter.mp hit).2
    · intro slot hit missing
      exact List.mem_filter.mpr ⟨hit, decide_eq_true missing⟩
  · rintro ⟨order, perm, rfl⟩
    exact ordered_mem policy rules visible hidden order perm

private theorem unique_choices (slots : Slots width) (unique : slots.Nodup) :
    (Retained.choices slots).Nodup := by
  induction slots with
  | nil => simp [Retained.choices]
  | cons slot rest ih =>
    obtain ⟨absent, tail⟩ := List.nodup_cons.mp unique
    have smaller := ih tail
    rw [Retained.choices, List.Nodup, List.pairwise_append]
    refine ⟨smaller, ?_, ?_⟩
    · simpa [List.pairwise_map, List.Nodup, ne_eq] using smaller
    · intro left member right added equal
      obtain ⟨suffix, _, rfl⟩ := List.mem_map.mp added
      apply absent
      apply ((Retained.choices_iff left rest).mp member).subset
      rw [equal]
      exact List.mem_cons_self

theorem unique_family : (discover policy rules visible hidden).Nodup := by
  exact (unique_choices (candidates hidden) ((distinct width).filter _)).filter _

def uniqueKey := safe policy rules visible hidden (mandatory policy rules visible hidden)

theorem uniqueKey_iff : uniqueKey policy rules visible hidden = true ↔
    ∃ key, discover policy rules visible hidden = [key] := by
  rw [uniqueKey, safe_iff policy rules visible hidden id]
  constructor
  · intro good
    have equal (kept : Slots width) (chosen : kept ∈ discover policy rules visible hidden) :
        mandatory policy rules visible hidden = kept := by
      obtain ⟨sub, _, minimal⟩ := (exact_keys policy rules visible hidden id kept).mp chosen
      have inside : mandatory policy rules visible hidden ⊆ kept := by
        intro slot hit
        exact (mandatory_iff policy rules visible hidden slot).mp hit kept chosen
      have needed := minimal _ inside good
      let test := fun slot => !safe policy rules visible hidden (dropSlot (candidates hidden) slot)
      have unchanged : kept.filter test = kept := List.filter_eq_self.mpr (by
        intro slot hit
        exact (List.mem_filter.mp (needed hit)).2)
      have retained := sub.filter test
      rw [unchanged] at retained
      exact full_sublist retained (((distinct width).filter _).filter _) inside
    have member := greedy_mem policy rules visible hidden
    have nodup := unique_family policy rules visible hidden
    generalize discover policy rules visible hidden = family at equal member nodup ⊢
    cases family with
    | nil => contradiction
    | cons first rest =>
      cases rest with
      | nil => exact ⟨first, rfl⟩
      | cons second tail =>
        have same := (equal first (by simp)).symm.trans (equal second (by simp))
        exact False.elim ((List.nodup_cons.mp nodup).1 (by simp [same]))
  · rintro ⟨key, only⟩
    have chosen : key ∈ discover policy rules visible hidden := by simp [only]
    apply monotone policy rules visible hidden id _
      ((exact_keys policy rules visible hidden id key).mp chosen).2.1
    intro slot member
    rw [mandatory_iff, only]
    simpa using member

theorem certified (kept : Slots width) (chosen : kept ∈ discover policy rules visible hidden) :
    kept.Nodup ∧ kept ⊆ hidden ∧
    (∀ rows, legal policy rules rows →
      List.Perm (grouped visible project hidden rows) (grouped visible project kept rows)) ∧
    ∀ slot ∈ kept, ∃ pair, Closure.explain rules (visible ++ dropSlot kept slot) hidden policy = some pair ∧
      let rows := [Prod.fst ∘ pair, Prod.snd ∘ pair]
      legal policy rules rows ∧ ¬ List.Perm (grouped visible project hidden rows)
        (grouped visible project (dropSlot kept slot) rows) := by
  obtain ⟨sub, good, _⟩ := (exact_keys policy rules visible hidden project kept).mp chosen
  have inside : kept ⊆ hidden := fun slot hit => (normalized hidden slot).mp (sub.subset hit)
  have unique : (candidates hidden).Nodup := (distinct width).filter _
  refine ⟨unique.sublist sub, inside, ?_, ?_⟩
  · exact fun rows valid => (fixed_key visible hidden project kept inside rows).mp (good rows valid)
  · intro slot hit
    obtain ⟨pair, found, valid, bad⟩ := deletion policy rules visible hidden project kept chosen slot hit
    have smaller : dropSlot kept slot ⊆ hidden := fun _ member => inside (List.mem_filter.mp member).1
    exact ⟨pair, found, valid, fun equal => bad ((fixed_key visible hidden project _ smaller _).mpr equal)⟩

private def mixed : Rules 3 := [([], [0], [1, 2]), ([], [1, 2], [0])]
#guard discover (fun _ => true) ([] : Rules 1) [] [0, 0] == [[0]]
#guard discover (fun _ => true) mixed [] [0, 1, 2] == [[1, 2], [0]]
#guard discover (fun _ => false) mixed [] [0, 1, 2] == [[]]
#guard discover (fun _ => true) ([] : Rules 2) [0] [0, 1] == [[1]]

#print axioms absence_first
#print axioms uniqueKey_iff
#print axioms mandatory_iff
#print axioms reachable
#print axioms ordered_mem
#print axioms greedy_mem
#print axioms fixed_key
#print axioms normalized
#print axioms unique_family
#print axioms certified
#print axioms safe_iff
#print axioms monotone
#print axioms exact_keys
#print axioms deletion

end HiddenKeys.Dependency.Guarded.Profiles.ContractKeys
