import StarDecision

namespace JoinTrial.StarDecision.StarRows

open JoinTrial SemiJoin

structure Row (Root : Type) where
  root : Root
  history : List (Option Parent)

variable {Root Output : Type} {arity : Nat}

def expand (key : Root → Key) (parents : List Parent) (kind : Kind)
    (row : Row Root) : List (Row Root) :=
  let extend := fun hit : Joined => Row.mk row.root (hit.2 :: row.history)
  match kind with
  | .inner => (innerRows (key row.root) parents).map extend
  | .left => (leftRows (key row.root) parents).map extend
  | .semi => if hasHit parents (key row.root) then [row] else []
  | .anti => if hasHit parents (key row.root) then [] else [row]

def execute (key : Root → Key) (tables : Tables arity) (rows : List (Row Root)) :
    Plan arity → List (Row Root)
  | [] => rows
  | (kind, idx) :: rest => execute key tables (rows.flatMap (expand key (tables idx) kind)) rest

theorem roots (key : Root → Key) (parents : List Parent) (kind : Kind) (row : Row Root) :
    (expand key parents kind row).map Row.root =
      List.replicate (factor kind (hits (key row.root) parents).length) row.root := by
  cases kind <;> cases found : hits (key row.root) parents <;>
    simp [expand, leftRows, innerRows, hasHit, factor, found, Function.comp_def,
      List.map_const', List.replicate_succ]

theorem copies (block : Root → List Output) (root : Root) (count width : Nat)
    (value : Output) (shape : block root = List.replicate width value) :
    (List.replicate count root).flatMap block = List.replicate (count * width) value := by
  induction count with
  | zero => simp
  | succ count prev =>
    rw [List.replicate_succ, List.flatMap_cons, shape, prev, List.replicate_append_replicate,
      Nat.succ_mul, Nat.add_comm]

theorem projected (key : Root → Key) (project : Root → Output) (tables : Tables arity)
    (rows : List (Row Root)) (plan : Plan arity) :
    (execute key tables rows plan).map (project ∘ Row.root) =
      rows.flatMap fun row => List.replicate (weight (hitsAt tables (key row.root)) plan)
        (project row.root) := by
  induction plan generalizing rows with
  | nil => induction rows <;> simp_all [execute, weight]
  | cons op rest ih =>
    obtain ⟨kind, idx⟩ := op
    rw [execute, ih, List.flatMap_assoc]
    apply congrArg (fun block => rows.flatMap block)
    funext row
    let block := fun root => List.replicate (weight (hitsAt tables (key root)) rest) (project root)
    have result := copies block row.root (factor kind (hits (key row.root) (tables idx)).length)
      (weight (hitsAt tables (key row.root)) rest) (project row.root) rfl
    rw [← roots key (tables idx) kind row, List.flatMap_map] at result
    exact result

def observe (key : Root → Key) (project : Root → Output) (tables : Tables arity)
    (inputs : List Root) (plan : Plan arity) :=
  (execute key tables (inputs.map fun root => ⟨root, []⟩) plan).map (project ∘ Row.root)

def Agree (key : Root → Key) (project : Root → Output) (facts : Contract arity)
    (first second : Plan arity) :=
  ∀ (tables : Tables arity) (inputs : List Root), Valid facts ⟨inputs.map key, tables⟩ →
    (observe key project tables inputs first).Perm (observe key project tables inputs second)

theorem singleton_iff (key : Root → Key) (project : Root → Output) (facts : Contract arity)
    (first second : Plan arity) : Agree key project facts first second ↔
    ∀ (tables : Tables arity) (root : Root), Valid facts ⟨[key root], tables⟩ →
      weight (hitsAt tables (key root)) first = weight (hitsAt tables (key root)) second := by
  constructor
  · intro agree tables root valid
    simpa [observe, projected] using (agree tables [root] valid).length_eq
  intro same
  intro tables inputs valid
  apply List.Perm.of_eq
  unfold observe
  rw [projected, projected, List.flatMap_map, List.flatMap_map, List.flatMap_def, List.flatMap_def]
  apply congrArg List.flatten
  apply List.map_congr_left
  intro root member
  have present := List.mem_map_of_mem (f := key) member
  have single : Valid facts ⟨[key root], tables⟩ := by
    refine ⟨?_, ?_, valid.2.2⟩
    · intro fact hit
      exact valid.1 fact ((List.mem_singleton.mp hit).symm ▸ present)
    · intro idx fact value hit
      exact valid.2.1 idx fact value ((List.mem_singleton.mp hit).symm ▸ present)
  simp only [same tables root single]

theorem sound (key : Root → Key) (project : Root → Output) {facts : Contract arity}
    {first second : Plan arity} (same : Equivalent facts first second) :
    Agree key project facts first second := by
  apply (singleton_iff ..).mpr
  intro tables root valid
  simpa only [run_one, List.length_replicate] using (same _ valid).length_eq

def Represents (key : Root → Key) :=
  (∃ root, key root = none) ∧ (∃ root value, key root = some value)

def Available (key : Root → Key) : Sample arity → Prop
  | none => ∃ root, key root = none
  | some _ => ∃ root value, key root = some value

theorem realizeAt (key : Root → Key) {facts : Contract arity}
    {probe : Sample arity} (covers : Available key probe) (ok : admitted facts probe) :
    ∃ (tables : Tables arity) (root : Root), Valid facts ⟨[key root], tables⟩ ∧
      hitsAt tables (key root) = sampleCounts probe := by
  cases probe with
  | none =>
    obtain ⟨root, found⟩ := covers
    refine ⟨fun _ => [], root, ?_⟩
    simp [admitted] at ok
    simp [found, Valid, ok, Inclusion, ParentUnique, hits, sampleCounts]
    rfl
  | some counts =>
    obtain ⟨root, value, found⟩ := covers
    have legal : Allowed facts counts := of_decide_eq_true ok
    refine ⟨fun idx => List.replicate (counts idx) ⟨some value, true⟩, root, ?_⟩
    rw [found]
    refine ⟨⟨fun _ => by simp [ChildNotNull], ?_, ?_⟩, ?_⟩
    · intro idx included target member
      have eq : target = value := by simpa using member
      subst target
      exact ⟨⟨some value, true⟩, by simp [Nat.ne_of_gt ((legal idx).1 included)], rfl⟩
    · intro idx unique target
      exact Nat.le_trans (List.length_filter_le _ _) (by simpa using (legal idx).2 unique)
    · funext idx; simp [hitsAt, hits, sqlEq, sampleCounts]

theorem decision (key : Root → Key) (project : Root → Output)
    (covers : Represents key)
    (facts : Contract arity) (first second : Plan arity) :
    equivalent facts first second = true ↔ Agree key project facts first second := by
  refine ⟨fun same => sound key project ((equivalent_iff ..).mp same), ?_⟩
  intro agree
  apply Classical.byContradiction
  intro failure
  rw [Bool.not_eq_true, equivalent_false_iff] at failure
  obtain ⟨db, found, _⟩ := failure
  unfold counterexample at found
  obtain ⟨probe, hit, _⟩ := Option.map_eq_some_iff.mp found
  have test := List.find?_some hit
  simp only [separates, Bool.and_eq_true, bne_iff_ne] at test
  have available : Available key probe := by
    cases probe with
    | none => exact covers.1
    | some => exact covers.2
  obtain ⟨tables, root, valid, counts⟩ := realizeAt key available test.1
  exact test.2 (counts ▸ (singleton_iff ..).mp agree tables root valid)

theorem uniform_iff (key : Root → Key) (project : Root → Output) :
    (∀ (size : Nat) (facts : Contract size) (first second : Plan size),
      equivalent facts first second = true ↔ Agree key project facts first second) ↔
    Represents key := by
  refine ⟨?_, fun covers _ => decision key project covers⟩
  intro uniform
  constructor
  · apply Classical.byContradiction
    intro absent
    have rejected : equivalent (arity := 1) [.included 0] [] [(.semi, 0)] ≠ true := by decide
    apply rejected
    apply (uniform 1 _ _ _).mpr
    apply (singleton_iff ..).mpr
    intro tables root valid
    cases found : key root with
    | none => exact False.elim (absent ⟨root, found⟩)
    | some value =>
      obtain ⟨parent, member, sameKey⟩ := valid.2.1 0 (by simp) value (by simp [found])
      have positive : 0 < hitsAt tables (some value) 0 :=
        List.length_pos_iff_exists_mem.mpr
          ⟨parent, List.mem_filter.mpr ⟨member, by simp [sameKey, sqlEq]⟩⟩
      simp [weight, factor, Nat.ne_of_gt positive]
  · apply Classical.byContradiction
    intro absent
    have rejected : equivalent (arity := 1) [] [] [(.anti, 0)] ≠ true := by decide
    apply rejected
    apply (uniform 1 _ _ _).mpr
    apply (singleton_iff ..).mpr
    intro tables root _
    cases found : key root with
    | some value => exact False.elim (absent ⟨root, value, found⟩)
    | none => simp [weight, factor, hitsAt, hits, sqlEq]

structure Domain where
  nullable : Bool
  concrete : Bool
  deriving DecidableEq

def Exact (key : Root → Key) (domain : Domain) : Prop :=
  (domain.nullable = true ↔ ∃ root, key root = none) ∧
  (domain.concrete = true ↔ ∃ root value, key root = some value)

def enabled (domain : Domain) : Sample arity → Bool
  | none => domain.nullable
  | some _ => domain.concrete

def restricted (domain : Domain) (facts : Contract arity) (first second : Plan arity) :=
  (candidates first second).all fun probe =>
    !(enabled domain probe && separates facts first second probe)

theorem restricted_iff (key : Root → Key) (project : Root → Output) (domain : Domain)
    (accurate : Exact key domain) (facts : Contract arity) (first second : Plan arity) :
    restricted domain facts first second = true ↔ Agree key project facts first second := by
  rw [singleton_iff, restricted, List.all_eq_true]
  constructor
  · intro clean tables root valid
    cases found : key root with
    | none =>
      have enabledNull := accurate.1.mpr ⟨root, found⟩
      have allowed : Fact.nonNull ∉ facts := fun fact => valid.1 fact (by simp [found])
      have test := clean none (by simp [candidates])
      have empty : hitsAt tables none = sampleCounts none := by
        funext idx; simp [hitsAt, hits, sqlEq, sampleCounts]
      rw [empty]
      simpa [enabled, enabledNull, separates, admitted, allowed] using test
    | some value =>
      have enabledKey := accurate.2.mpr ⟨root, value, found⟩
      apply probes_complete facts first second
      · intro counts member legal
        have test := clean (some counts) (List.mem_cons_of_mem _ (List.mem_map_of_mem member))
        have ok : admitted facts (some counts) := decide_eq_true legal
        simpa [enabled, enabledKey, separates, ok, sampleCounts] using test
      · intro idx
        refine ⟨?_, fun unique => valid.2.2 idx unique value⟩
        intro included
        obtain ⟨parent, member, sameKey⟩ := valid.2.1 idx included value (by simp [found])
        exact List.length_pos_iff_exists_mem.mpr
          ⟨parent, List.mem_filter.mpr ⟨member, by simp [sqlEq, sameKey]⟩⟩
  · intro same probe _
    cases failure : enabled domain probe && separates facts first second probe
    · rfl
    exfalso
    simp only [Bool.and_eq_true, separates, bne_iff_ne] at failure
    have available : Available key probe := by
      have active := failure.1
      cases probe with
      | none => exact accurate.1.mp active
      | some => exact accurate.2.mp active
    obtain ⟨tables, root, valid, counts⟩ := realizeAt key available failure.2.1
    exact failure.2.2 (counts ▸ same tables root valid)

def inferDomain (facts : Contract arity) (first second : Plan arity) : Domain :=
  ⟨!(separates facts first second none), restricted ⟨false, true⟩ facts first second⟩

def Within (actual safe : Domain) : Prop :=
  (actual.nullable → safe.nullable) ∧ (actual.concrete → safe.concrete)

theorem weakestDomain (key : Root → Key) (project : Root → Output) (domain : Domain)
    (accurate : Exact key domain) (facts : Contract arity) (first second : Plan arity) :
    Agree key project facts first second ↔ Within domain (inferDomain facts first second) := by
  rw [← restricted_iff key project domain accurate]
  unfold Within inferDomain restricted
  simp only [List.all_eq_true]
  constructor
  · intro clean
    constructor
    · intro nullable
      simpa [enabled, nullable] using clean none (by simp [candidates])
    · intro concrete probe member
      cases probe with
      | none => rfl
      | some counts => simpa [enabled, concrete] using clean (some counts) member
  · rintro ⟨nullSafe, keySafe⟩ probe member
    cases probe with
    | none =>
      by_cases nullable : domain.nullable
      · simpa [enabled, nullable] using nullSafe nullable
      · simp [enabled, nullable]
    | some counts =>
      by_cases concrete : domain.concrete
      · simpa [enabled, concrete] using keySafe concrete (some counts) member
      · simp [enabled, concrete]

theorem inferenceControls :
    inferDomain (arity := 1) [.included 0] [] [(.semi, 0)] = ⟨false, true⟩ ∧
    inferDomain (arity := 1) [] [] [(.anti, 0)] = ⟨true, false⟩ ∧
    inferDomain (arity := 1) [] [] [(.inner, 0)] = ⟨false, false⟩ ∧
    inferDomain (arity := 1) [.unique 0] [] [(.left, 0)] = ⟨true, true⟩ := by decide

#print axioms weakestDomain
#print axioms inferenceControls

private def sample : Tables 1 := fun _ => [⟨some 0, false⟩, ⟨some 0, true⟩]

theorem freshChoices :
    (execute id sample [⟨some 0, []⟩] [(.inner, 0), (.inner, 0)]).map
      (fun row => row.history.map (Option.map Parent.active)) =
      [[some false, some false], [some true, some false],
       [some false, some true], [some true, some true]] := by decide

theorem padding :
    (execute id (arity := 1) (fun _ => [⟨none, true⟩]) [⟨none, []⟩]
      [(.left, 0), (.anti, 0)]).map (fun row => row.history.map Option.isSome) =
      [[false]] := by decide

theorem collision :
    observe id (fun _ => ()) sample [some 0, some 1] [(.semi, 0)] =
    observe id (fun _ => ()) sample [some 0, some 1] [(.anti, 0)] ∧
    observe id id sample [some 0, some 1] [(.semi, 0)] ≠
    observe id id sample [some 0, some 1] [(.anti, 0)] := by decide

theorem domainControls :
    restricted (arity := 1) ⟨false, true⟩ [.included 0] [] [(.semi, 0)] = true ∧
    restricted (arity := 1) ⟨true, true⟩ [.included 0] [] [(.semi, 0)] = false ∧
    restricted (arity := 1) ⟨true, false⟩ [] [] [(.anti, 0)] = true ∧
    restricted (arity := 1) ⟨true, true⟩ [] [] [(.anti, 0)] = false ∧
    restricted (arity := 1) ⟨false, false⟩ [] [] [(.inner, 0)] = true := by decide

#print axioms domainControls
#print axioms restricted_iff
#print axioms roots
#print axioms copies
#print axioms projected
#print axioms singleton_iff
#print axioms sound
#print axioms realizeAt
#print axioms uniform_iff
#print axioms decision
#print axioms freshChoices
#print axioms padding
#print axioms collision

end JoinTrial.StarDecision.StarRows
