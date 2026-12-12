import SemiJoin

namespace JoinTrial.StarDecision

open JoinTrial SemiJoin

inductive Kind where
  | inner | left | semi | anti
  deriving DecidableEq, Repr

abbrev Plan (arity : Nat) := List (Kind × Fin arity)
abbrev Tables (arity : Nat) := Fin arity → List Parent
abbrev Counts (arity : Nat) := Fin arity → Nat

structure DB (arity : Nat) where
  children : List Key
  tables : Tables arity

variable {arity : Nat}

def step (parents : List Parent) (children : List Key) : Kind → List Key
  | .inner => childOnly (innerJoin children parents)
  | .left => childOnly (leftJoin children parents)
  | .semi => existsRows children parents
  | .anti => notExistsRows children parents

def run (tables : Tables arity) (children : List Key) : Plan arity → List Key
  | [] => children
  | (kind, idx) :: rest => run tables (step (tables idx) children kind) rest

def hitsAt (tables : Tables arity) (child : Key) : Counts arity :=
  fun idx => (hits child (tables idx)).length

def factor : Kind → Nat → Nat
  | .inner, count => count
  | .left, count => max count 1
  | .semi, count => if count = 0 then 0 else 1
  | .anti, count => if count = 0 then 1 else 0

def weight (counts : Counts arity) : Plan arity → Nat
  | [] => 1
  | (kind, idx) :: rest => factor kind (counts idx) * weight counts rest

private theorem step_append (parents : List Parent) (kind : Kind) (xs ys : List Key) :
    step parents (xs ++ ys) kind = step parents xs kind ++ step parents ys kind := by
  cases kind <;> simp [step, childOnly, innerJoin, leftJoin, existsRows, notExistsRows]

private theorem step_one (parents : List Parent) (kind : Kind) (child : Key) :
    step parents [child] kind = List.replicate (factor kind (hits child parents).length) child := by
  cases kind with
  | inner => simp [step, projectedInner_eq_replicate, factor]
  | left =>
    simp only [step, childOnly, leftJoin, List.flatMap_singleton, leftRows, innerRows]
    cases hits child parents with
    | nil => rfl
    | cons parent more => simp [factor, Function.comp_def, List.replicate_succ, List.map_const']
  | semi | anti =>
    cases eq : hits child parents <;>
      simp [step, existsRows, notExistsRows, hasHit, factor, eq]

private theorem run_append (tables : Tables arity) (plan : Plan arity) (xs ys : List Key) :
    run tables (xs ++ ys) plan = run tables xs plan ++ run tables ys plan := by
  induction plan generalizing xs ys with
  | nil => rfl
  | cons op rest ih => simp only [run, step_append, ih]

private theorem run_copies (tables : Tables arity) (plan : Plan arity) (child : Key) (copies : Nat) :
    run tables (List.replicate copies child) plan =
      List.replicate (copies * weight (hitsAt tables child) plan) child := by
  induction plan generalizing copies with
  | nil => simp [run, weight]
  | cons op rest ih =>
    obtain ⟨kind, idx⟩ := op
    have repeated : step (tables idx) (List.replicate copies child) kind =
        List.replicate (copies * factor kind (hitsAt tables child idx)) child := by
      induction copies with
      | zero => cases kind <;> simp [step, childOnly, innerJoin, leftJoin, existsRows, notExistsRows]
      | succ count prev =>
        rw [List.replicate_succ, ← List.singleton_append, step_append, step_one, prev,
          List.replicate_append_replicate, Nat.succ_mul, Nat.add_comm]
        rfl
    rw [run, repeated, ih, weight, Nat.mul_assoc]

theorem run_one (tables : Tables arity) (child : Key) (plan : Plan arity) :
    run tables [child] plan = List.replicate (weight (hitsAt tables child) plan) child := by
  simpa using run_copies tables plan child 1

theorem run_eq (tables : Tables arity) (children : List Key) (plan : Plan arity) :
    run tables children plan = children.flatMap fun child =>
      List.replicate (weight (hitsAt tables child) plan) child := by
  induction children with
  | nil => simpa using run_copies tables plan none 0
  | cons child rest ih =>
    rw [← List.singleton_append, run_append, run_one, ih]
    simp

inductive Fact (arity : Nat) where
  | nonNull
  | included (idx : Fin arity)
  | unique (idx : Fin arity)
  deriving DecidableEq, Repr

abbrev Contract (arity : Nat) := List (Fact arity)

def Valid (facts : Contract arity) (db : DB arity) : Prop :=
  (.nonNull ∈ facts → ChildNotNull db.children) ∧
  (∀ idx, .included idx ∈ facts → Inclusion db.children (db.tables idx)) ∧
  (∀ idx, .unique idx ∈ facts → ParentUnique (db.tables idx))

def Equivalent (facts : Contract arity) (first second : Plan arity) : Prop :=
  ∀ db : DB arity, Valid facts db →
    (run db.tables db.children first).Perm (run db.tables db.children second)

abbrev Legal (facts : Contract arity) (idx : Fin arity) (count : Nat) : Prop :=
  (.included idx ∈ facts → 0 < count) ∧ (.unique idx ∈ facts → count ≤ 1)

abbrev Allowed (facts : Contract arity) (counts : Counts arity) : Prop :=
  ∀ idx, Legal facts idx (counts idx)

def baseline (plan : Plan arity) : Counts arity :=
  fun idx => if (.anti, idx) ∈ plan then 0 else 1

private theorem live_factor {counts : Counts arity} {plan : Plan arity}
    (live : weight counts plan ≠ 0) {kind : Kind} {idx : Fin arity} (mem : (kind, idx) ∈ plan) :
    factor kind (counts idx) ≠ 0 := by
  induction plan with
  | nil => cases mem
  | cons op rest ih =>
    obtain ⟨opKind, opIdx⟩ := op
    rw [weight, Nat.mul_ne_zero_iff] at live
    rcases List.mem_cons.mp mem with eq | tail
    · cases eq; exact live.1
    · exact ih live.2 tail

private theorem live_zero {counts : Counts arity} {plan : Plan arity}
    (live : weight counts plan ≠ 0) {idx : Fin arity} (anti : (.anti, idx) ∈ plan) :
    counts idx = 0 := by
  simpa [factor] using live_factor live anti

private theorem baseline_live {counts : Counts arity} {plan : Plan arity}
    (live : weight counts plan ≠ 0) : weight (baseline plan) plan = 1 := by
  suffices ∀ rest : Plan arity, rest ⊆ plan → weight (baseline plan) rest = 1 from
    this plan (fun _ mem => mem)
  intro rest
  induction rest with
  | nil => intro; rfl
  | cons op rest ih =>
    obtain ⟨kind, idx⟩ := op
    intro sub
    have mem := sub (List.mem_cons_self (a := (kind, idx)))
    have keeps := live_factor live mem
    rw [weight, ih (fun _ tail => sub (List.mem_cons_of_mem _ tail)), Nat.mul_one]
    by_cases anti : (.anti, idx) ∈ plan
    · rw [live_zero live anti] at keeps
      cases kind <;> simp_all [baseline, factor]
    · cases kind <;> simp_all [baseline, factor]

def changeAt (counts : Counts arity) (idx : Fin arity) (value : Nat) : Counts arity :=
  fun other => if other = idx then value else counts other

private theorem splice (plan : Plan arity) (base current : Counts arity) (idx : Fin arity) (value : Nat)
    (same : current idx = base idx) :
    weight (changeAt current idx value) plan * weight base plan =
      weight current plan * weight (changeAt base idx value) plan := by
  induction plan with
  | nil => rfl
  | cons op rest ih =>
    obtain ⟨kind, other⟩ := op
    simp only [weight]
    rw [Nat.mul_mul_mul_comm, ih, Nat.mul_mul_mul_comm (factor kind (current other))]
    by_cases eq : other = idx
    · subst other; simp [changeAt, same, Nat.mul_comm]
    · simp [changeAt, eq]

private def degree (idx : Fin arity) : Plan arity → Nat
  | [] => 0
  | (kind, other) :: rest =>
    (if other = idx ∧ (kind = .inner ∨ kind = .left) then 1 else 0) + degree idx rest

private theorem positive_axis (plan : Plan arity) (base : Counts arity) (idx : Fin arity) {value : Nat}
    (positive : 0 < value) :
    weight (changeAt base idx value) plan =
      weight (changeAt base idx 1) plan * value ^ degree idx plan := by
  induction plan with
  | nil => simp [weight, degree]
  | cons op rest ih =>
    obtain ⟨kind, other⟩ := op
    rw [weight, ih, weight, degree, Nat.pow_add, Nat.mul_mul_mul_comm (factor kind _)]
    by_cases eq : other = idx
    · subst other
      cases kind <;> simp [changeAt, factor, Nat.ne_of_gt positive, Nat.max_eq_left positive]
    · simp [changeAt, eq]

private theorem axis_eq (first second : Plan arity) (base : Counts arity) (idx : Fin arity)
    (facts : Contract arity) (agree : ∀ sample, sample ≤ 2 → Legal facts idx sample →
      weight (changeAt base idx sample) first = weight (changeAt base idx sample) second)
    (value : Nat) (legal : Legal facts idx value) :
    weight (changeAt base idx value) first = weight (changeAt base idx value) second := by
  by_cases small : value ≤ 2
  · exact agree value small legal
  have one := agree 1 (by decide) ⟨fun _ => by decide, fun _ => by decide⟩
  have two := agree 2 (by decide) ⟨fun _ => by decide, fun unique => by
    have := legal.2 unique; omega⟩
  rw [positive_axis first base idx (by omega : 0 < value),
    positive_axis second base idx (by omega : 0 < value), one]
  rw [positive_axis first base idx (by decide : 0 < 2),
    positive_axis second base idx (by decide : 0 < 2), one] at two
  by_cases dead : weight (changeAt base idx 1) second = 0
  · simp [dead]
  have powers := Nat.eq_of_mul_eq_mul_left (Nat.pos_of_ne_zero dead) two
  have degrees : degree idx first = degree idx second := by
    rcases Nat.lt_trichotomy (degree idx first) (degree idx second) with lt | eq | gt
    · exact False.elim (Nat.ne_of_lt (Nat.pow_lt_pow_right (by decide : 1 < 2) lt) powers)
    · exact eq
    · exact False.elim (Nat.ne_of_lt (Nat.pow_lt_pow_right (by decide : 1 < 2) gt) powers.symm)
  rw [degrees]

def probes (plan : Plan arity) : List (Counts arity) :=
  baseline plan :: (List.finRange arity).flatMap fun idx =>
    [changeAt (baseline plan) idx 0, changeAt (baseline plan) idx 1, changeAt (baseline plan) idx 2]

private theorem mem_indices (idx : Fin arity) : idx ∈ List.finRange arity :=
  List.mem_ofFn.mpr ⟨idx, rfl⟩

private theorem probe_small {plan : Plan arity} {counts : Counts arity} (mem : counts ∈ probes plan) :
    (∀ idx, counts idx ≤ 2) ∧ ∀ idx other, counts idx = 2 → counts other = 2 → idx = other := by
  have bound (idx : Fin arity) : baseline plan idx ≤ 1 := by unfold baseline; split <;> decide
  rcases List.mem_cons.mp mem with eq | tail
  · subst counts
    exact ⟨fun idx => Nat.le_trans (bound idx) (by decide), fun idx _ eq _ => by
      have := bound idx; omega⟩
  obtain ⟨axis, _, choice⟩ := List.mem_flatMap.mp tail
  simp only [List.mem_cons, List.not_mem_nil, or_false] at choice
  have below (idx : Fin arity) (ne : idx ≠ axis) : counts idx ≤ 1 := by
    rcases choice with rfl | rfl | rfl <;> simpa [changeAt, ne] using bound idx
  have only (idx : Fin arity) (two : counts idx = 2) : idx = axis := by
    by_cases eq : idx = axis
    · exact eq
    · have := below idx eq; omega
  refine ⟨fun idx => ?_, fun idx other left right => (only idx left).trans (only other right).symm⟩
  by_cases eq : idx = axis
  · subst idx; rcases choice with rfl | rfl | rfl <;> simp [changeAt]
  · exact Nat.le_trans (below idx eq) (by decide)

private theorem change_allowed {facts : Contract arity} {base : Counts arity} (ok : Allowed facts base)
    {idx : Fin arity} {value : Nat} (legal : Legal facts idx value) :
    Allowed facts (changeAt base idx value) := by
  intro other
  by_cases eq : other = idx
  · subst other; simpa [changeAt] using legal
  · simpa [changeAt, eq] using ok other

private theorem from_live (facts : Contract arity) (first second : Plan arity)
    (agree : ∀ sample ∈ probes first, Allowed facts sample → weight sample first = weight sample second)
    (counts : Counts arity) (ok : Allowed facts counts) (live : weight counts first ≠ 0) :
    weight counts first = weight counts second := by
  have valid : Allowed facts (baseline first) := by
    intro idx
    unfold baseline
    split
    · rename_i anti; rw [← live_zero live anti]; exact ok idx
    · exact ⟨fun _ => by decide, fun _ => by decide⟩
  have one := baseline_live live
  have otherOne := (agree _ List.mem_cons_self valid).symm.trans one
  have axis (idx : Fin arity) (value : Nat) (legal : Legal facts idx value) :
      weight (changeAt (baseline first) idx value) first =
        weight (changeAt (baseline first) idx value) second := by
    apply axis_eq first second (baseline first) idx facts _ value legal
    intro sample bound legalSample
    apply agree _ _ (change_allowed valid legalSample)
    apply List.mem_cons_of_mem
    apply List.mem_flatMap.mpr
    refine ⟨idx, mem_indices idx, ?_⟩
    have : sample = 0 ∨ sample = 1 ∨ sample = 2 := by omega
    rcases this with rfl | rfl | rfl <;> simp
  suffices ∀ indices : List (Fin arity), ∀ current : Counts arity, Allowed facts current →
      (∀ idx, idx ∉ indices → current idx = baseline first idx) →
      weight current first = weight current second from
    this (List.finRange arity) counts ok (fun idx absent => False.elim (absent (mem_indices idx)))
  intro indices
  induction indices with
  | nil =>
    intro current _ outside
    have eq : current = baseline first := funext fun idx => outside idx (by simp)
    rw [eq, one, otherOne]
  | cons idx rest ih =>
    intro current allowed outside
    let reset := changeAt current idx (baseline first idx)
    have same : reset idx = baseline first idx := by simp [reset, changeAt]
    have prev : weight reset first = weight reset second := by
      apply ih reset (change_allowed allowed (valid idx))
      intro other absent
      by_cases eq : other = idx
      · subst other; exact same
      · simp [reset, changeAt, eq, outside other (by simp [eq, absent])]
    have restore : changeAt reset idx (current idx) = current := by
      funext other; by_cases eq : other = idx <;> simp [changeAt, reset, eq]
    have lhs := splice first (baseline first) reset idx (current idx) same
    have rhs := splice second (baseline first) reset idx (current idx) same
    rw [restore, one, Nat.mul_one, prev, axis idx _ (allowed idx)] at lhs
    rw [restore, otherOne, Nat.mul_one] at rhs
    exact lhs.trans rhs.symm

theorem probes_complete (facts : Contract arity) (first second : Plan arity)
    (agree : ∀ sample ∈ probes first ++ probes second, Allowed facts sample →
      weight sample first = weight sample second) (counts : Counts arity) (ok : Allowed facts counts) :
    weight counts first = weight counts second := by
  by_cases leftDead : weight counts first = 0
  · by_cases rightDead : weight counts second = 0
    · exact leftDead.trans rightDead.symm
    · exact (from_live facts second first (fun sample mem valid =>
        (agree sample (List.mem_append_right _ mem) valid).symm) counts ok rightDead).symm
  · exact from_live facts first second (fun sample mem =>
      agree sample (List.mem_append_left _ mem)) counts ok leftDead

abbrev Sample (arity : Nat) := Option (Counts arity)

def sampleCounts : Sample arity → Counts arity
  | none => fun _ => 0
  | some counts => counts

def admitted (facts : Contract arity) : Sample arity → Bool
  | none => decide (.nonNull ∉ facts)
  | some counts => decide (Allowed facts counts)

def realize : Sample arity → DB arity
  | none => ⟨[none], fun _ => []⟩
  | some counts => ⟨[some 0], fun idx => List.replicate (counts idx) ⟨some 0, true⟩⟩

def candidates (first second : Plan arity) : List (Sample arity) :=
  none :: (probes first ++ probes second).map some

theorem candidate_count (first second : Plan arity) :
    (candidates first second).length = 6 * arity + 3 := by
  have size (plan : Plan arity) : (probes plan).length = 3 * arity + 1 := by
    have axes (indices : List (Fin arity)) : (indices.flatMap fun idx =>
        [changeAt (baseline plan) idx 0, changeAt (baseline plan) idx 1,
          changeAt (baseline plan) idx 2]).length = 3 * indices.length := by
      induction indices with
      | nil => rfl
      | cons idx rest ih => rw [List.flatMap_cons, List.length_append, ih]; simp; omega
    simp only [probes, List.length_cons, axes, List.length_finRange]
  simp only [candidates, List.length_cons, List.length_map, List.length_append, size]
  omega

def separates (facts : Contract arity) (first second : Plan arity) (sample : Sample arity) : Bool :=
  admitted facts sample && weight (sampleCounts sample) first != weight (sampleCounts sample) second

def counterexample (facts : Contract arity) (first second : Plan arity) : Option (DB arity) :=
  ((candidates first second).find? (separates facts first second)).map realize

def equivalent (facts : Contract arity) (first second : Plan arity) : Bool :=
  (counterexample facts first second).isNone

def Small (db : DB arity) : Prop :=
  (db.children = [none] ∨ db.children = [some 0]) ∧ (∀ idx, (db.tables idx).length ≤ 2) ∧
  ∀ idx other, (db.tables idx).length = 2 → (db.tables other).length = 2 → idx = other

def Separating (facts : Contract arity) (first second : Plan arity) (db : DB arity) : Prop :=
  Valid facts db ∧ ¬ (run db.tables db.children first).Perm (run db.tables db.children second)

private theorem realize_valid {facts : Contract arity} {sample : Sample arity}
    (ok : admitted facts sample) : Valid facts (realize sample) := by
  cases sample with
  | none =>
    simp [admitted] at ok
    simp [Valid, realize, ok, Inclusion, ParentUnique, hits]
  | some counts =>
    have legal : Allowed facts counts := of_decide_eq_true ok
    refine ⟨fun _ => by simp [ChildNotNull, realize], ?_, ?_⟩
    · intro idx included key mem
      have eq : key = 0 := by simpa [realize] using mem
      subst key
      have positive := (legal idx).1 included
      exact ⟨⟨some 0, true⟩, by simp [realize, Nat.ne_of_gt positive], rfl⟩
    · intro idx unique key
      exact Nat.le_trans (List.length_filter_le _ _)
        (by simpa [realize] using (legal idx).2 unique)

private theorem realize_length (sample : Sample arity) (plan : Plan arity) :
    (run (realize sample).tables (realize sample).children plan).length =
      weight (sampleCounts sample) plan := by
  cases sample with
  | none => simp [realize, run_one]; rfl
  | some counts =>
    have eq : hitsAt (realize (some counts)).tables (some 0) = counts := by
      funext idx; simp [hitsAt, realize, hits, sqlEq]
    change (run (realize (some counts)).tables [some 0] plan).length = weight counts plan
    rw [run_one, eq, List.length_replicate]

private theorem realize_small {first second : Plan arity} {sample : Sample arity}
    (mem : sample ∈ candidates first second) : Small (realize sample) := by
  cases sample with
  | none => simp [Small, realize]
  | some counts =>
    simp [candidates] at mem
    refine ⟨Or.inr rfl, ?_⟩
    simp only [realize, List.length_replicate]
    exact mem.elim (fun left => probe_small left) (fun right => probe_small right)

theorem counterexample_some {facts : Contract arity} {first second : Plan arity} {db : DB arity}
    (found : counterexample facts first second = some db) :
    Small db ∧ Separating facts first second db := by
  unfold counterexample at found
  obtain ⟨sample, hit, rfl⟩ := Option.map_eq_some_iff.mp found
  have test := List.find?_some hit
  simp only [separates, Bool.and_eq_true, bne_iff_ne] at test
  refine ⟨realize_small (List.mem_of_find?_eq_some hit), realize_valid test.1, ?_⟩
  intro perm
  apply test.2
  simpa only [realize_length] using perm.length_eq

private theorem allowed_hits {facts : Contract arity} {db : DB arity} (valid : Valid facts db)
    {key : Nat} (mem : some key ∈ db.children) : Allowed facts (hitsAt db.tables (some key)) := by
  intro idx
  refine ⟨fun included => ?_, fun unique => valid.2.2 idx unique key⟩
  obtain ⟨parent, row, eq⟩ := valid.2.1 idx included key mem
  exact List.length_pos_iff_exists_mem.mpr
    ⟨parent, List.mem_filter.mpr ⟨row, by simp [sqlEq, eq]⟩⟩

def allOnes (arity : Nat) : DB arity := realize (some (fun _ => 1))

theorem allOnes_valid (facts : Contract arity) : Valid facts (allOnes arity) := by
  apply realize_valid
  exact decide_eq_true (show Allowed facts (fun _ => 1) from
    fun _ => ⟨fun _ => Nat.zero_lt_one, fun _ => Nat.le_refl 1⟩)

theorem contracts_nonvacuous (arity : Nat) :
    ∃ db : DB arity, db.children = [some 0] ∧ (∀ idx, (db.tables idx).length = 1) ∧
      hitsAt db.tables (some 0) = (fun _ => 1) ∧ ∀ facts, Valid facts db :=
  ⟨allOnes arity, rfl, fun _ => rfl, rfl, allOnes_valid⟩

private theorem no_counterexample {facts : Contract arity} {first second : Plan arity}
    (miss : counterexample facts first second = none) : Equivalent facts first second := by
  have agree (sample : Sample arity) (mem : sample ∈ candidates first second)
      (ok : admitted facts sample = true) :
      weight (sampleCounts sample) first = weight (sampleCounts sample) second := by
    rw [counterexample, Option.map_eq_none_iff, List.find?_eq_none] at miss
    simpa [separates, ok] using miss sample mem
  intro db valid
  rw [run_eq, run_eq, List.flatMap_def, List.flatMap_def]
  apply List.Perm.of_eq
  apply congrArg List.flatten
  apply List.map_congr_left
  intro child mem
  apply congrArg (fun copies => List.replicate copies child)
  cases child with
  | none =>
    have allowedNull : .nonNull ∉ facts := fun present => valid.1 present mem
    have zero : hitsAt db.tables none = sampleCounts (arity := arity) none := by
      funext idx; simp [hitsAt, hits, sqlEq, sampleCounts]
    rw [zero]
    exact agree none List.mem_cons_self (by simp [admitted, allowedNull])
  | some key =>
    apply probes_complete facts first second _ _ (allowed_hits valid mem)
    intro sample inProbes ok
    exact agree (some sample) (List.mem_cons_of_mem _ (List.mem_map_of_mem inProbes))
      (decide_eq_true ok)

theorem equivalent_iff (facts : Contract arity) (first second : Plan arity) :
    equivalent facts first second = true ↔ Equivalent facts first second := by
  unfold equivalent
  cases result : counterexample facts first second with
  | none => exact ⟨fun _ => no_counterexample result, fun _ => rfl⟩
  | some db =>
    obtain ⟨_, valid, differs⟩ := counterexample_some result
    exact ⟨(fun impossible => by cases impossible), fun same => False.elim (differs (same db valid))⟩

theorem equivalent_false_iff (facts : Contract arity) (first second : Plan arity) :
    equivalent facts first second = false ↔ ∃ db, counterexample facts first second = some db ∧
      Small db ∧ Separating facts first second db := by
  constructor
  · intro rejected
    cases result : counterexample facts first second with
    | none => simp [equivalent, result] at rejected
    | some db => exact ⟨db, rfl, counterexample_some result⟩
  · rintro ⟨db, found, _⟩; simp [equivalent, found]

theorem small_model (facts : Contract arity) (first second : Plan arity) :
    ¬ Equivalent facts first second ↔ ∃ db, Small db ∧ Separating facts first second db := by
  constructor
  · intro different
    rw [← equivalent_iff, Bool.not_eq_true, equivalent_false_iff] at different
    obtain ⟨db, _, witness⟩ := different
    exact ⟨db, witness⟩
  · rintro ⟨db, _, valid, differs⟩ same; exact differs (same db valid)

#print axioms run_eq
#print axioms probes_complete
#print axioms candidate_count
#print axioms counterexample_some
#print axioms allOnes_valid
#print axioms contracts_nonvacuous
#print axioms equivalent_iff
#print axioms equivalent_false_iff
#print axioms small_model

end JoinTrial.StarDecision
