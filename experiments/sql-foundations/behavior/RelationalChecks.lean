import PeriodOverlap

/- The join-match and disjoint-key checks in kumosql-checks/src/relational.rs.

   Both generated queries first group the in-scope rows of a side by their
   key tuple (`Gen::tuple_counts`), dropping tuples with a NULL under SQL
   matching. `JoinMatchCheck::violation_sql` LEFT JOINs each in-scope child
   row to those parent groups and classifies the count with a CASE;
   `disjoint_query` JOINs the two grouped sides. The model evaluates these
   query shapes over bags (lists) of already projected key tuples with
   Kleene logic for `=` and two-valued `IS NOT DISTINCT FROM`, and compares
   them with the reference semantics `JoinMatchCheck::evaluate` and
   `DisjointKeysCheck::evaluate`. Scope filters are a TRUE/FALSE/UNKNOWN
   predicate applied identically on both sides. Column projection and
   deduplication of repeated key columns, the emitted text and BigQuery
   type coercion are outside the model. -/
namespace RelationalChecks

set_option linter.unusedSectionVars false

open PeriodOverlap (and3 all3 eq3 and3_true all3_true dedup mem_dedup dedup_nodup countEq
  countEq_pos groupCount mem_groupCount)

inductive Matching where
  | sql | nullSafe
  deriving DecidableEq

section Model

variable {V : Type} [DecidableEq V]

abbrev Key (V : Type) := List (Option V)

/-- `participates`: a key can agree with anything under the matching mode. -/
def participates : Matching → Key V → Bool
  | .sql, k => k.all Option.isSome
  | .nullSafe, _ => true

/-- One positional comparison: `=` or `IS NOT DISTINCT FROM`. -/
def cmp : Matching → Option V → Option V → Option Bool
  | .sql, a, b => eq3 a b
  | .nullSafe, a, b => some (decide (a = b))

/-- The generated ON condition (`AND` of positional comparisons) is TRUE. -/
def agree (m : Matching) (k1 k2 : Key V) : Bool := all3 (List.zipWith (cmp m) k1 k2) == some true

/-- On keys of one arity, the ON condition is TRUE exactly when the left key
    participates and the tuples are equal: SQL `=` never matches NULL. -/
theorem agree_iff (m : Matching) {k1 k2 : Key V} (len : k1.length = k2.length) :
    agree m k1 k2 = true ↔ participates m k1 = true ∧ k1 = k2 := by
  unfold agree
  rw [beq_iff_eq, all3_true]
  induction k1 generalizing k2 with
  | nil => cases k2 <;> cases m <;> simp_all [participates]
  | cons a as ih =>
    cases k2 with
    | nil => simp at len
    | cons b bs =>
      simp only [List.length_cons, Nat.add_right_cancel_iff] at len
      simp only [List.zipWith_cons_cons, List.mem_cons, forall_eq_or_imp, ih len,
        List.cons.injEq]
      cases m with
      | nullSafe => simp [cmp, participates]
      | sql =>
        cases a <;> cases b <;> simp [cmp, eq3, participates, and_left_comm]

theorem agree_symm_eq (m : Matching) {k1 k2 : Key V} (len : k1.length = k2.length)
    (h : agree m k1 k2 = true) : k1 = k2 := ((agree_iff m len).mp h).2

/-- The parent (or one side's) groups: in-scope, participating key tuples
    with their row counts. -/
def groups (m : Matching) (keys : List (Key V)) : List (Key V × Nat) :=
  groupCount (keys.filter (participates m))

/-- How many in-scope rows carry `k` (the reference map lookup). -/
def carried (m : Matching) (keys : List (Key V)) (k : Key V) : Nat :=
  if participates m k then (keys.filter fun x => decide (x = k)).length else 0

/-- All keys of the check have the common arity `n`. -/
def Arity (n : Nat) (keys : List (Key V)) : Prop := ∀ k ∈ keys, k.length = n

theorem countEq_filter (m : Matching) (keys : List (Key V)) (k : Key V)
    (hp : participates m k = true) :
    countEq k (keys.filter (participates m)) = (keys.filter fun x => decide (x = k)).length := by
  unfold countEq
  rw [List.filter_filter]
  congr 1
  apply List.filter_congr
  intro x _
  by_cases e : x = k
  · subst e; simp [hp]
  · simp [e]

theorem filter_unique {α β : Type} [DecidableEq α] (gs : List (α × β))
    (nd : (gs.map Prod.fst).Nodup) (p : α × β → Bool) (k : α) (v : β)
    (hp : ∀ g ∈ gs, p g = true ↔ g.1 = k) (mem : (k, v) ∈ gs) : gs.filter p = [(k, v)] := by
  induction gs with
  | nil => simp at mem
  | cons g rest ih =>
    simp only [List.map_cons, List.nodup_cons] at nd
    rw [List.filter_cons]
    by_cases gk : g.1 = k
    · have pg : p g = true := (hp g (.head _)).mpr gk
      have none : rest.filter p = [] := by
        apply List.filter_eq_nil_iff.mpr
        intro x mx px
        have := (hp x (.tail _ mx)).mp px
        exact nd.1 (List.mem_map.mpr ⟨x, mx, this.trans gk.symm⟩)
      have gv : g = (k, v) := by
        rcases List.mem_cons.mp mem with e | mr
        · exact e.symm
        · exact absurd (List.mem_map.mpr ⟨_, mr, rfl⟩) (gk ▸ nd.1)
      rw [if_pos pg, none, gv]
    · have pg : ¬ p g = true := fun h => gk ((hp g (.head _)).mp h)
      rw [if_neg pg]
      have mr : (k, v) ∈ rest := by
        rcases List.mem_cons.mp mem with e | mr
        · exact absurd (e ▸ rfl) gk
        · exact mr
      exact ih nd.2 (fun x mx => hp x (.tail _ mx)) mr

theorem groups_nodup (m : Matching) (keys : List (Key V)) :
    ((groups m keys).map Prod.fst).Nodup := by
  unfold groups groupCount
  rw [List.map_map]
  have : (Prod.fst ∘ fun g => (g, countEq g (keys.filter (participates m)))) = id := rfl
  rw [this, List.map_id]
  exact dedup_nodup _

theorem groups_len (m : Matching) (n : Nat) (keys : List (Key V)) (ar : Arity n keys) :
    ∀ g ∈ groups m keys, g.1.length = n := by
  intro g hg
  unfold groups groupCount at hg
  obtain ⟨k, mk, rfl⟩ := List.mem_map.mp hg
  exact ar k (List.mem_filter.mp (mem_dedup.mp mk)).1

/-- The groups a key agrees with: at most one, holding exactly the reference
    count. Grouping before the join keeps duplicate parents from multiplying
    child rows. -/
theorem matched_groups (m : Matching) (n : Nat) (keys : List (Key V)) (ar : Arity n keys)
    (c : Key V) (hc : c.length = n) :
    (groups m keys).filter (fun g => agree m c g.1) =
      if participates m c ∧ 0 < carried m keys c then [(c, carried m keys c)] else [] := by
  have sel : ∀ g ∈ groups m keys, agree m c g.1 = true ↔
      participates m c = true ∧ g.1 = c := by
    intro g hg
    rw [agree_iff m (hc.trans (groups_len m n keys ar g hg).symm)]
    exact and_congr_right (fun _ => eq_comm)
  by_cases h : participates m c = true ∧ 0 < carried m keys c
  · rw [if_pos h]
    obtain ⟨hp, pos⟩ := h
    have inG : (c, carried m keys c) ∈ groups m keys := by
      unfold groups
      rw [mem_groupCount, countEq_filter m keys c hp]
      simp only [carried, hp, if_true] at pos ⊢
      exact ⟨pos, trivial⟩
    exact filter_unique _ (groups_nodup m keys) _ c _
      (fun g mg => (sel g mg).trans ⟨fun h => h.2, fun h => ⟨hp, h⟩⟩) inG
  · rw [if_neg h]
    apply List.filter_eq_nil_iff.mpr
    intro g mg ag
    obtain ⟨hp, gc⟩ := (sel g mg).mp ag
    apply h
    refine ⟨hp, ?_⟩
    unfold groups at mg
    obtain ⟨k, v⟩ := g
    simp only at gc
    subst gc
    obtain ⟨pos, rfl⟩ := mem_groupCount.mp mg
    rw [countEq_filter m keys k hp] at pos
    simpa [carried, hp] using pos

/-! ### Join match -/

structure Bounds where
  min : Nat
  max : Option Nat

/-- `MatchBounds::validate`: nonempty and not vacuous. -/
def Bounds.Valid (b : Bounds) : Prop :=
  (∀ mx, b.max = some mx → b.min ≤ mx) ∧ ¬ (b.min = 0 ∧ b.max = none)

/-- `MatchBounds::allows`. -/
def Bounds.allows (b : Bounds) (k : Nat) : Bool :=
  decide (b.min ≤ k) && match b.max with | some mx => decide (k ≤ mx) | none => true

inductive Reason where
  | nullKey | noMatch | tooFew | fanout
  deriving DecidableEq

/-- The reference reason of `JoinMatchCheck::evaluate`. -/
def refReason (b : Bounds) (m : Matching) (c : Key V) (k : Nat) : Option Reason :=
  if b.allows k then none
  else if k < b.min then
    if !participates m c then some .nullKey
    else if k = 0 then some .noMatch
    else some .tooFew
  else some .fanout

/-- `p._n < min`, UNKNOWN (not taken) for NULL. -/
def below : Option Nat → Nat → Bool
  | some k, mn => decide (k < mn)
  | none, _ => false

/-- `p._n > max`, UNKNOWN (not taken) for NULL. -/
def above : Option Nat → Option Nat → Bool
  | some mx, some k => decide (mx < k)
  | _, _ => false

/-- The emitted CASE on the joined group count `n` (`p._n`, NULL when no group
    matched). Comparisons with NULL are UNKNOWN, so their arm is skipped. -/
def sqlReason (b : Bounds) (m : Matching) (c : Key V) (n : Option Nat) : Option Reason :=
  if 1 ≤ b.min ∧ m = .sql ∧ c.any Option.isNone = true then some .nullKey
  else if 1 ≤ b.min ∧ n = none then some .noMatch
  else if 2 ≤ b.min ∧ below n b.min = true then some .tooFew
  else if above b.max n = true then some .fanout
  else none

/-- `p._n` after the LEFT JOIN: the single matched group's count, else NULL. -/
def joinedCount (m : Matching) (parents : List (Key V)) (c : Key V) : Option Nat :=
  match (groups m parents).filter (fun g => agree m c g.1) with
  | [] => none
  | g :: _ => some g.2

/-- The LEFT JOIN emits exactly one row per in-scope child row, and `p._n`
    is the reference match count when positive and NULL when it is zero. -/
theorem joined_count (m : Matching) (n : Nat) (parents : List (Key V)) (ar : Arity n parents)
    (c : Key V) (hc : c.length = n) :
    ((groups m parents).filter (fun g => agree m c g.1)).length ≤ 1 ∧
    joinedCount m parents c =
      if participates m c ∧ 0 < carried m parents c then some (carried m parents c) else none := by
  unfold joinedCount
  rw [matched_groups m n parents ar c hc]
  by_cases h : participates m c = true ∧ 0 < carried m parents c <;> simp [h]

theorem null_arm (m : Matching) (c : Key V) :
    (m = .sql ∧ c.any Option.isNone = true) ↔ participates m c = false := by
  cases m <;> simp [participates, List.any_eq_true]

theorem allows_zero (b : Bounds) : b.allows 0 = true ↔ b.min = 0 := by
  unfold Bounds.allows
  cases b.max <;> simp

/-- The CASE arms agree with the reference classification for any count `k`
    that is zero whenever the key cannot participate. -/
theorem reason_core (b : Bounds) (valid : b.Valid) (m : Matching) (c : Key V) (k : Nat)
    (hz : participates m c = false → k = 0) :
    sqlReason b m c (if participates m c = true ∧ 0 < k then some k else none) =
      refReason b m c k := by
  obtain ⟨ordered, nonvacuous⟩ := valid
  have allows_iff : b.allows k = true ↔ b.min ≤ k ∧ ∀ mx, b.max = some mx → k ≤ mx := by
    unfold Bounds.allows
    cases b.max <;> simp
  cases hp : participates m c with
  | false =>
    have hk := hz hp
    subst hk
    have arm := (null_arm m c).mpr hp
    rw [if_neg (by simp)]
    unfold sqlReason refReason
    by_cases h1 : 1 ≤ b.min
    · rw [if_pos ⟨h1, arm⟩, if_neg (by rw [allows_iff]; omega), if_pos (by omega)]
      simp [hp]
    · have na : b.allows 0 = true := (allows_zero b).mpr (by omega)
      rw [if_neg (fun h => h1 h.1), if_neg (fun h => h1 h.1), if_neg (fun h => by omega),
        if_neg (by simp [above]), if_pos na]
  | true =>
    have arm : ¬ (1 ≤ b.min ∧ m = .sql ∧ c.any Option.isNone = true) := by
      intro h; have := (null_arm m c).mp h.2; simp [hp] at this
    rcases Nat.eq_zero_or_pos k with z | pos
    · subst z
      rw [if_neg (by simp)]
      unfold sqlReason refReason
      rw [if_neg arm]
      by_cases h1 : 1 ≤ b.min
      · rw [if_pos ⟨h1, rfl⟩, if_neg (by rw [allows_iff]; omega), if_pos (by omega)]
        simp [hp]
      · have na : b.allows 0 = true := (allows_zero b).mpr (by omega)
        rw [if_neg (fun h => h1 h.1), if_neg (fun h => by omega), if_neg (by simp [above]),
          if_pos na]
    · rw [if_pos ⟨rfl, pos⟩]
      unfold sqlReason refReason
      rw [if_neg arm, if_neg (fun h => by simp at h)]
      by_cases lt : k < b.min
      · rw [if_pos ⟨by omega, by simp [below, lt]⟩, if_neg (by rw [allows_iff]; omega),
          if_pos lt, if_neg (by simp [hp]), if_neg (by omega)]
      · rw [if_neg (fun h => by simp [below] at h; omega), if_neg lt]
        cases bm : b.max with
        | none =>
          rw [if_neg (by simp [above]), if_pos ((allows_iff).mpr ⟨by omega, by simp [bm]⟩)]
        | some mx =>
          by_cases gt : mx < k
          · rw [if_pos (by simp [above, gt]),
              if_neg (by rw [allows_iff]; intro h; have := h.2 mx bm; omega)]
          · rw [if_neg (by simp [above, gt]),
              if_pos ((allows_iff).mpr ⟨by omega, fun x e => by
                rw [bm] at e; cases e; omega⟩)]

/-- The generated CASE reports exactly the reference reason for every in-scope
    child row, and `COALESCE(p._n, 0)` is the reference match count. -/
theorem reason_agrees (b : Bounds) (valid : b.Valid) (m : Matching) (n : Nat)
    (parents : List (Key V)) (ar : Arity n parents) (c : Key V) (hc : c.length = n) :
    sqlReason b m c (joinedCount m parents c) = refReason b m c (carried m parents c) ∧
    (joinedCount m parents c).getD 0 = carried m parents c := by
  obtain ⟨_, jc⟩ := joined_count m n parents ar c hc
  have zero : participates m c = false → carried m parents c = 0 := by
    intro h; simp [carried, h]
  rw [jc]
  refine ⟨reason_core b valid m c _ zero, ?_⟩
  by_cases h : participates m c = true ∧ 0 < carried m parents c
  · simp [h]
  · rw [if_neg h]
    simp only [Option.getD_none]
    by_cases hp : participates m c = true
    · have : ¬ 0 < carried m parents c := fun pos => h ⟨hp, pos⟩
      omega
    · exact (zero (by simpa using hp)).symm

theorem filterMap_ext {α β : Type} {f g : α → Option β} {l : List α}
    (h : ∀ x ∈ l, f x = g x) : l.filterMap f = l.filterMap g := by
  induction l with
  | nil => rfl
  | cons x xs ih =>
    simp only [List.filterMap_cons, h x (.head _), ih (fun y m => h y (.tail _ m))]

/-- One in-scope child row out of bounds: its position, match count, reason. -/
structure Hit where
  row : Nat
  count : Nat
  reason : Reason
  deriving DecidableEq

/-- The child rows: key tuple and the scope filter's three-valued result. -/
def inScope {α : Type} (rows : List (α × Option Bool)) : List (Nat × α) :=
  ((List.range rows.length).zip rows).filterMap fun p =>
    if p.2.2 = some true then some (p.1, p.2.1) else none

/-- `JoinMatchCheck::evaluate`: every in-scope child row out of bounds, in order. -/
def evaluate (b : Bounds) (m : Matching) (parents : List (Key V))
    (children : List (Key V × Option Bool)) : List Hit :=
  (inScope children).filterMap fun x =>
    (refReason b m x.2 (carried m parents x.2)).map fun r => ⟨x.1, carried m parents x.2, r⟩

/-- The generated query with child identity columns: one row per violating
    in-scope child row, from the LEFT JOIN and CASE, `WHERE _r IS NOT NULL`. -/
def withIdentity (b : Bounds) (m : Matching) (parents : List (Key V))
    (children : List (Key V × Option Bool)) : List Hit :=
  (inScope children).filterMap fun x =>
    (sqlReason b m x.2 (joinedCount m parents x.2)).map
      fun r => ⟨x.1, (joinedCount m parents x.2).getD 0, r⟩

/-- The generated query without identity columns: the violating rows grouped
    by key, `matches` and `violation`, with `violating_rows` = `COUNT(*)`. -/
def grouped (b : Bounds) (m : Matching) (parents : List (Key V))
    (children : List (Key V × Option Bool)) : List ((Key V × Nat × Reason) × Nat) :=
  groupCount ((inScope children).filterMap fun x =>
    (sqlReason b m x.2 (joinedCount m parents x.2)).map
      fun r => (x.2, (joinedCount m parents x.2).getD 0, r))

theorem inScope_len {α : Type} {rows : List (α × Option Bool)} {i : Nat} {x : α}
    (h : (i, x) ∈ inScope rows) : ∃ f, (x, f) ∈ rows := by
  unfold inScope at h
  obtain ⟨⟨j, y, f⟩, m, e⟩ := List.mem_filterMap.mp h
  by_cases hf : f = some true
  · rw [if_pos hf] at e
    simp only [Option.some.injEq, Prod.mk.injEq] at e
    obtain ⟨rfl, rfl⟩ := e
    exact ⟨f, (List.of_mem_zip m).2⟩
  · rw [if_neg hf] at e
    simp at e

/-- With identity columns the query reports exactly the reference rows: every
    out-of-bounds in-scope child row once, duplicates kept, with its count
    and reason. -/
theorem identity_exact (b : Bounds) (valid : b.Valid) (m : Matching) (n : Nat)
    (parents : List (Key V)) (children : List (Key V × Option Bool))
    (ar : Arity n parents) (arc : ∀ c ∈ children, c.1.length = n) :
    withIdentity b m parents children = evaluate b m parents children := by
  unfold withIdentity evaluate
  apply filterMap_ext
  intro ⟨i, c⟩ mem
  obtain ⟨f, mc⟩ := inScope_len mem
  obtain ⟨r, g⟩ := reason_agrees b valid m n parents ar c (arc _ mc)
  simp only [r, g]

/-- Without identity columns, a reported group's `violating_rows` is the number
    of in-scope child rows with that key, match count and reason; no other
    group is reported. -/
theorem grouped_exact (b : Bounds) (valid : b.Valid) (m : Matching) (n : Nat)
    (parents : List (Key V)) (children : List (Key V × Option Bool))
    (ar : Arity n parents) (arc : ∀ c ∈ children, c.1.length = n)
    (k : Key V) (cnt : Nat) (r : Reason) (rows : Nat) :
    ((k, cnt, r), rows) ∈ grouped b m parents children ↔
      0 < rows ∧ rows = ((inScope children).filter fun x =>
        decide (x.2 = k ∧ carried m parents x.2 = cnt ∧
          refReason b m x.2 (carried m parents x.2) = some r)).length := by
  have same : ((inScope children).filterMap fun (x : Nat × Key V) =>
      (sqlReason b m x.2 (joinedCount m parents x.2)).map
        fun r => (x.2, (joinedCount m parents x.2).getD 0, r)) =
      ((inScope children).filterMap fun (x : Nat × Key V) =>
        (refReason b m x.2 (carried m parents x.2)).map
          fun r => (x.2, carried m parents x.2, r)) := by
    apply filterMap_ext
    intro ⟨i, c⟩ mem
    obtain ⟨f, mc⟩ := inScope_len mem
    obtain ⟨e, g⟩ := reason_agrees b valid m n parents ar c (arc _ mc)
    simp only [e, g]
  unfold grouped
  rw [same, mem_groupCount]
  suffices key : countEq (k, cnt, r) ((inScope children).filterMap fun (x : Nat × Key V) =>
      (refReason b m x.2 (carried m parents x.2)).map
        fun r => (x.2, carried m parents x.2, r)) = ((inScope children).filter fun x =>
        decide (x.2 = k ∧ carried m parents x.2 = cnt ∧
          refReason b m x.2 (carried m parents x.2) = some r)).length by
    rw [key]
  unfold countEq
  generalize inScope children = xs
  induction xs with
  | nil => simp
  | cons x xs ih =>
    obtain ⟨i, c⟩ := x
    cases h : refReason b m c (carried m parents c) with
    | none => simp [h, ih]
    | some rr =>
      simp only [List.filterMap_cons, h, Option.map_some, List.filter_cons]
      by_cases e : c = k ∧ carried m parents c = cnt ∧ rr = r
      · obtain ⟨rfl, rfl, rfl⟩ := e
        simp [ih]
      · have e' : ¬ (c = k ∧ carried m parents c = cnt ∧ some rr = some r) := by simpa using e
        simp only [Prod.mk.injEq, decide_eq_true_eq] at ih ⊢
        rw [if_neg (by simpa using e), if_neg e']
        exact ih

/-- Under SQL matching a child key with a NULL never matches; with `min ≥ 1`
    it is reported as `null_key`. Under null-safe matching NULL matches NULL. -/
theorem null_key (b : Bounds) (pos : 1 ≤ b.min) (parents : List (Key V)) (c : Key V)
    (hn : c.any Option.isNone = true) :
    carried .sql parents c = 0 ∧ refReason b .sql c 0 = some .nullKey := by
  have hp : participates .sql c = false := (null_arm .sql c).mp ⟨rfl, hn⟩
  refine ⟨by simp [carried, hp], ?_⟩
  unfold refReason Bounds.allows
  have : ¬ b.min ≤ 0 := by omega
  simp [this, hp]

example : carried .nullSafe [[(none : Option Nat)], [none]] [none] = 2 := by rfl
example : carried .sql [[(none : Option Nat)], [none]] [none] = 0 := by rfl

/-- Negative control: joining child rows to ungrouped parents fans a
    duplicated parent out into two output rows for one child row. -/
example : (([[some (1 : Nat)], [some 1]] : List (Key Nat)).filter (agree .sql [some 1])).length = 2 ∧
    ((groups .sql ([[some (1 : Nat)], [some 1]] : List (Key Nat))).filter
      (fun g => agree .sql [some 1] g.1)).length = 1 := by
  constructor <;> rfl

/-! ### Disjoint keys -/

/-- `disjoint_query`: grouped sides joined on the key; each row is
    `(key, left_rows, right_rows)`. -/
def disjoint (m : Matching) (left right : List (Key V)) : List (Key V × Nat × Nat) :=
  (groups m left).flatMap fun g =>
    ((groups m right).filter fun h => agree m g.1 h.1).map fun h => (g.1, g.2, h.2)

/-- Exactly the shared participating keys are reported, with the number of
    in-scope rows carrying each on both sides. -/
theorem disjoint_mem (m : Matching) (n : Nat) (left right : List (Key V))
    (al : Arity n left) (arr : Arity n right) (k : Key V) (a b : Nat) :
    (k, a, b) ∈ disjoint m left right ↔
      participates m k = true ∧ 0 < a ∧ 0 < b ∧ a = carried m left k ∧ b = carried m right k := by
  unfold disjoint
  simp only [List.mem_flatMap, List.mem_map, Prod.mk.injEq]
  constructor
  · rintro ⟨⟨g, ga⟩, mg, ⟨h, hb⟩, mh, e1, e2, e3⟩
    subst e1 e2 e3
    have glen := groups_len m n left al _ mg
    rw [matched_groups m n right arr _ glen] at mh
    split at mh
    · rename_i hc
      simp only [List.mem_singleton, Prod.mk.injEq] at mh
      obtain ⟨rfl, rfl⟩ := mh
      unfold groups at mg
      obtain ⟨pos, rfl⟩ := mem_groupCount.mp mg
      refine ⟨hc.1, pos, hc.2, ?_, rfl⟩
      rw [countEq_filter m left _ hc.1]
      simp [carried, hc.1]
    · simp at mh
  · rintro ⟨hp, pa, pb, rfl, rfl⟩
    have klen : k.length = n := by
      have : carried m left k ≠ 0 := by omega
      unfold carried at this
      simp only [hp, if_true] at this
      obtain ⟨x, mx⟩ := List.exists_mem_of_ne_nil (left.filter fun x => decide (x = k))
        (fun z => this (by rw [z]; rfl))
      obtain ⟨mx, ex⟩ := List.mem_filter.mp mx
      simp only [decide_eq_true_eq] at ex
      exact ex ▸ al x mx
    refine ⟨(k, carried m left k), ?_, (k, carried m right k), ?_, rfl, rfl, rfl⟩
    · unfold groups
      rw [mem_groupCount, countEq_filter m left k hp]
      simp only [carried, hp, if_true] at pa ⊢
      exact ⟨pa, by simp⟩
    · rw [matched_groups m n right arr k klen, if_pos ⟨hp, pb⟩]
      exact List.mem_singleton.mpr rfl

/-- Each shared key is reported once. -/
theorem disjoint_once (m : Matching) (n : Nat) (left right : List (Key V))
    (al : Arity n left) (arr : Arity n right) :
    ((disjoint m left right).map Prod.fst).Nodup := by
  unfold disjoint
  have nd := groups_nodup m left
  have len := groups_len m n left al
  generalize groups m left = gs at nd len
  induction gs with
  | nil => simp
  | cons g gs ih =>
    simp only [List.flatMap_cons, List.map_append, List.map_map]
    simp only [List.map_cons, List.nodup_cons] at nd
    rw [matched_groups m n right arr g.1 (len g (.head _))]
    have rest := ih nd.2 (fun x m => len x (.tail _ m))
    split
    · simp only [List.map_cons, List.map_nil, Function.comp, List.singleton_append,
        List.nodup_cons]
      refine ⟨fun hm => nd.1 ?_, rest⟩
      obtain ⟨x, mx, ex⟩ := List.mem_map.mp hm
      obtain ⟨y, my, ey⟩ := List.mem_flatMap.mp mx
      obtain ⟨z, _, rfl⟩ := List.mem_map.mp ey
      exact List.mem_map.mpr ⟨y, my, ex⟩
    · simpa using rest

/-- Zero rows exactly when no participating in-scope key occurs on both sides. -/
theorem disjoint_empty_iff (m : Matching) (n : Nat) (left right : List (Key V))
    (al : Arity n left) (arr : Arity n right) :
    disjoint m left right = [] ↔
      ∀ k ∈ left, k ∈ right → participates m k = false := by
  constructor
  · intro h k ml mr
    apply Classical.byContradiction
    intro hp
    have hp : participates m k = true := by simpa using hp
    have pos : ∀ xs : List (Key V), k ∈ xs → 0 < carried m xs k := by
      intro xs mx
      simp only [carried, hp, if_true]
      exact List.length_pos_iff.mpr (List.ne_nil_of_mem (List.mem_filter.mpr ⟨mx, by simp⟩))
    have := (disjoint_mem m n left right al arr k _ _).mpr
      ⟨hp, pos left ml, pos right mr, rfl, rfl⟩
    rw [h] at this
    simp at this
  · intro h
    apply List.eq_nil_iff_forall_not_mem.mpr
    rintro ⟨k, a, b⟩ mem
    obtain ⟨hp, pa, pb, rfl, rfl⟩ := (disjoint_mem m n left right al arr k a b).mp mem
    have mem_of : ∀ xs : List (Key V), 0 < carried m xs k → k ∈ xs := by
      intro xs pos
      simp only [carried, hp, if_true] at pos
      obtain ⟨x, mx⟩ := List.exists_mem_of_ne_nil _ (List.length_pos_iff.mp pos)
      obtain ⟨mx, ex⟩ := List.mem_filter.mp mx
      simp only [decide_eq_true_eq] at ex
      exact ex ▸ mx
    have := h k (mem_of left pa) (mem_of right pb)
    simp [hp] at this

/-- NULL keys on both sides are shared only under null-safe matching. -/
example : disjoint .sql [[(none : Option Nat)]] [[none]] = [] ∧
    disjoint .nullSafe [[(none : Option Nat)]] [[none], [none]] = [([none], 1, 2)] := by
  constructor <;> rfl

end Model

#print axioms reason_agrees
#print axioms identity_exact
#print axioms grouped_exact
#print axioms disjoint_mem
#print axioms disjoint_once
#print axioms disjoint_empty_iff
end RelationalChecks
