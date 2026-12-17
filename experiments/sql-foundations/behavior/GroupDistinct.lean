/-!
The GROUP BY and DISTINCT certificate
(crates/kumosql-prover/src/plan/certificate/group_distinct.rs).

`record` accepts a pair when one side groups a scan by a single key column
and projects exactly that key, the other side projects the same column of
the same scan with DISTINCT, and the names agree when they are compared.
`replay` recomputes `record` and compares every field. The model states the
bag equality the accepted layout stands for, with values that include NULL
(grouping and DISTINCT both treat NULLs as one value).
-/
namespace GroupDistinct

abbrev Row (V : Type) := List (Option V)

def col (c : Nat) (r : Row V) : Option V := (r[c]?).join

/-- Grouping: one group per key value, in first-occurrence order. -/
def addRow [DecidableEq V] (c : Nat) (gs : List (Option V × List (Row V))) (r : Row V) :
    List (Option V × List (Row V)) :=
  if gs.any (·.1 == col c r) then gs.map fun g => if g.1 == col c r then (g.1, g.2 ++ [r]) else g
  else gs ++ [(col c r, [r])]

/-- `SELECT k FROM t GROUP BY k`. -/
def groupBy [DecidableEq V] (c : Nat) (t : List (Row V)) : List (Row V) :=
  (t.foldl (addRow c) []).map fun g => [g.1]

/-- Duplicate removal keeping the last occurrence. -/
def dedup [DecidableEq α] : List α → List α
  | [] => []
  | x :: xs => if x ∈ xs then dedup xs else x :: dedup xs

/-- `SELECT DISTINCT k FROM t`. -/
def distinct [DecidableEq V] (c : Nat) (t : List (Row V)) : List (Row V) :=
  dedup (t.map fun r => [col c r])

theorem dedup_mem [DecidableEq α] (a : α) : ∀ l : List α, a ∈ dedup l ↔ a ∈ l
  | [] => Iff.rfl
  | x :: xs => by
    simp only [dedup]
    split
    · rw [dedup_mem a xs]
      constructor
      · exact List.mem_cons_of_mem x
      · intro h
        rcases List.mem_cons.mp h with e | e
        · exact e ▸ ‹x ∈ xs›
        · exact e
    · simp [dedup_mem a xs]

theorem dedup_nodup [DecidableEq α] : ∀ l : List α, (dedup l).Nodup
  | [] => List.nodup_nil
  | x :: xs => by
    simp only [dedup]
    split
    · exact dedup_nodup xs
    · rename_i h
      exact List.nodup_cons.mpr ⟨by rwa [dedup_mem], dedup_nodup xs⟩

theorem addRow_keys [DecidableEq V] (c : Nat) (gs : List (Option V × List (Row V))) (r : Row V) :
    (addRow c gs r).map (·.1) =
      if col c r ∈ gs.map (·.1) then gs.map (·.1) else gs.map (·.1) ++ [col c r] := by
  unfold addRow
  by_cases h : col c r ∈ gs.map (·.1)
  · have : gs.any (·.1 == col c r) = true := by
      obtain ⟨g, m, e⟩ := List.mem_map.mp h
      exact List.any_eq_true.mpr ⟨g, m, by simp [e]⟩
    simp only [this, if_true, h, List.map_map]
    congr 1
    funext g
    simp only [Function.comp]
    split <;> rfl
  · have : gs.any (·.1 == col c r) = false := by
      apply Bool.eq_false_iff.mpr
      intro a
      obtain ⟨g, m, e⟩ := List.any_eq_true.mp a
      exact h (List.mem_map.mpr ⟨g, m, by simpa using e⟩)
    simp [this, h]

theorem fold_keys [DecidableEq V] (c : Nat) : ∀ (t : List (Row V)) (gs : List (Option V × List (Row V))),
    (gs.map (·.1)).Nodup →
      ((t.foldl (addRow c) gs).map (·.1)).Nodup ∧
      ∀ k, k ∈ (t.foldl (addRow c) gs).map (·.1) ↔ k ∈ gs.map (·.1) ∨ ∃ r ∈ t, col c r = k
  | [], gs, n => ⟨n, by simp⟩
  | r :: t, gs, n => by
    simp only [List.foldl_cons]
    have step : ((addRow c gs r).map (·.1)).Nodup ∧
        ∀ k, k ∈ (addRow c gs r).map (·.1) ↔ k ∈ gs.map (·.1) ∨ k = col c r := by
      rw [addRow_keys]
      split
      · exact ⟨n, fun k => ⟨Or.inl, fun h => h.elim id (fun e => e ▸ ‹_›)⟩⟩
      · rename_i h
        refine ⟨List.perm_append_comm.nodup_iff.mpr (List.nodup_cons.mpr ⟨h, n⟩), ?_⟩
        intro k
        simp
    obtain ⟨n', mem⟩ := fold_keys c t (addRow c gs r) step.1
    refine ⟨n', fun k => ?_⟩
    rw [mem k, step.2 k]
    simp only [List.mem_cons, exists_eq_or_imp]
    constructor
    · rintro ((a | a) | a)
      · exact Or.inl a
      · exact Or.inr (Or.inl a.symm)
      · exact Or.inr (Or.inr a)
    · rintro (a | a | a)
      · exact Or.inl (Or.inl a)
      · exact Or.inl (Or.inr a.symm)
      · exact Or.inr a

/-- cert.group: grouping by a single column and projecting the key returns
    the same bag as DISTINCT on that column, NULL included. -/
theorem group_eq_distinct [DecidableEq V] (c : Nat) (t : List (Row V)) :
    (groupBy c t).Perm (distinct c t) := by
  obtain ⟨n, mem⟩ := fold_keys c t [] List.nodup_nil
  have gn : (groupBy c t).Nodup := by
    unfold groupBy
    have : (t.foldl (addRow c) []).map (fun g => [g.1]) =
        ((t.foldl (addRow c) []).map (·.1)).map fun k => [k] := by simp [List.map_map, Function.comp_def]
    rw [this]
    exact List.Pairwise.map (fun k => [k]) (fun a b h e => h (by simpa using e)) n
  have gm : ∀ a, a ∈ groupBy c t ↔ a ∈ distinct c t := by
    intro a
    unfold groupBy distinct
    rw [dedup_mem]
    have : (t.foldl (addRow c) []).map (fun g => [g.1]) =
        ((t.foldl (addRow c) []).map (·.1)).map fun k => [k] := by simp [List.map_map, Function.comp_def]
    rw [this]
    constructor
    · intro h
      obtain ⟨k, m, e⟩ := List.mem_map.mp h
      obtain ⟨r, mr, kr⟩ := ((mem k).mp m).resolve_left (by simp)
      exact List.mem_map.mpr ⟨r, mr, by rw [kr, e]⟩
    · intro h
      obtain ⟨r, mr, e⟩ := List.mem_map.mp h
      exact List.mem_map.mpr ⟨col c r, (mem _).mpr (Or.inr ⟨r, mr, rfl⟩), e⟩
  have dn : (distinct c t).Nodup := dedup_nodup _
  refine List.perm_iff_count.mpr fun a => ?_
  rw [gn.count, dn.count]
  simp only [gm a]

#print axioms group_eq_distinct

/-! The certificate check. -/

inductive Direction
  | groupByToDistinct
  | distinctToGroupBy
deriving DecidableEq

/-- What `side` extracts: the scanned relation, the scan column of the
    grouping key (on the GROUP BY side), the projected scan column and the
    output name. -/
structure Side where
  source : String
  group : Option Nat
  column : Nat
  name : String
deriving DecidableEq

/-- The claim fields of `Certificate` (fingerprints are omitted). -/
structure Claim where
  direction : Direction
  groupColumn : Nat
  beforeColumn : Nat
  afterColumn : Nat
deriving DecidableEq

def record (compareNames : Bool) (l r : Side) : Option Claim :=
  let pick := match l.group, r.group with
    | some c, none => some (Direction.groupByToDistinct, c)
    | none, some c => some (Direction.distinctToGroupBy, c)
    | _, _ => none
  match pick with
  | none => none
  | some (d, g) =>
    if l.source ≠ r.source || l.column ≠ r.column || g ≠ l.column ||
        (compareNames && l.name ≠ r.name) then none
    else some ⟨d, g, l.column, r.column⟩

def replay (compareNames : Bool) (cert : Claim) (l r : Side) : Bool := record compareNames l r == some cert

/-- The result of one side over a database of named relations. -/
def sem [DecidableEq V] (db : String → List (Row V)) (s : Side) : List (Row V) :=
  match s.group with
  | some g => groupBy g (db s.source)
  | none => distinct s.column (db s.source)

/-- cert.group: a replayed certificate establishes, on every database, the
    same bag for the two sides, and equal output names when names are
    compared. -/
theorem replay_sound [DecidableEq V] {compareNames : Bool} {cert : Claim} {l r : Side}
    (ok : replay compareNames cert l r = true) (db : String → List (Row V)) :
    (sem db l).Perm (sem db r) ∧ (compareNames = true → l.name = r.name) := by
  simp only [replay, beq_iff_eq] at ok
  unfold record at ok
  cases gl : l.group <;> cases gr : r.group <;> simp only [gl, gr] at ok
  all_goals first | cases ok | skip
  all_goals
    split at ok
    · cases ok
    · rename_i h
      simp only [Bool.or_eq_true, decide_eq_true_eq, Bool.and_eq_true, not_or, not_and,
        Decidable.not_not, ne_eq] at h
      obtain ⟨⟨⟨s, c⟩, g⟩, n⟩ := h
      refine ⟨?_, fun e => n e⟩
      simp only [sem, gl, gr, s, c] at *
      first
        | (rw [g]; exact group_eq_distinct _ _)
        | (rw [g]; exact (group_eq_distinct _ _).symm)

/-- cert.group negative control: the same layout over different columns is
    not a bag equality, which is why `record` compares the columns. -/
theorem column_matters :
    record false ⟨"t", some 0, 0, "k"⟩ ⟨"t", none, 1, "k"⟩ = none ∧
    ¬ (sem (fun _ => [[some (1 : Int), some 2]]) ⟨"t", some 0, 0, "k"⟩).Perm
      (sem (fun _ => [[some (1 : Int), some 2]]) ⟨"t", none, 1, "k"⟩) := by
  refine ⟨by decide, fun h => ?_⟩
  have := h.mem_iff (a := [some 1])
  simp [sem, groupBy, distinct, addRow, col, dedup] at this

#print axioms replay_sound
#print axioms column_matters

end GroupDistinct
