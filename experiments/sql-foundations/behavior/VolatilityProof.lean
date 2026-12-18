import RustVolatility
import IdentityProof

namespace VolatilityGate
open DynamicIdentity

/-- Independent spelling policy for calls that cannot be justified by
    breaking ties alike. Names here have passed through base_name. -/
def Fresh (n : String) : Prop :=
  n = "RAND" ∨ n = "GENERATE_UUID" ∨ n = "NEWID" ∨ n = "UUID" ∨ n = "KEYS.NEW_KEYSET" ∨
  n = "KEYS.NEW_WRAPPED_KEYSET" ∨ n = "KEYS.ROTATE_KEYSET" ∨ n = "KEYS.ROTATE_WRAPPED_KEYSET" ∨
  n = "AEAD.ENCRYPT" ∨ n = "KEYS.REWRAP_KEYSET" ∨ n = "AI.GENERATE" ∨
  n = "AI.GENERATE_BOOL" ∨ n = "AI.GENERATE_DOUBLE" ∨ n = "AI.GENERATE_INT" ∨ n = "AI.IF" ∨
  n = "AI.SCORE" ∨ n = "AI.CLASSIFY" ∨ n = "AI.EMBED" ∨ n = "AI.SIMILARITY"

abbrev Approx (n : String) : Prop :=
  "APPROX_".toList.isPrefixOf n.toList = true ∨ "HLL_COUNT.".toList.isPrefixOf n.toList = true

theorem per_row_iff (n : String) : n ∈ perRow ↔ Fresh n := by
  simp [perRow, Fresh]

theorem prefix_disjoint {n : String} (h : Approx n) : n ∉ stable ∧ n ∉ ordered := by
  constructor <;> intro mem
  · simp [stable] at mem
    rcases mem with h'|h'|h'|h'|h'|h' <;> subst n <;> exact (by decide : ¬ Approx _) h
  · simp [ordered] at mem
    rcases mem with h'|h'|h'|h'|h'|h' <;> subst n <;> exact (by decide : ¬ Approx _) h

theorem approximate_prefix {n : String} (h : n ∈ approximate) : Approx n := by
  simp [approximate] at h
  rcases h with h|h|h|h|h|h|h|h <;> subst n <;> decide

theorem call_iff (c : Call) :
    hardCall c = true ↔ byWindow c = false ∧ (Fresh (base c.name) ∨ Approx (base c.name)) := by
  have step (n : String) (b : Bool) :
      (if b then false else if perRow.contains n then true
       else if stable.contains n || ordered.contains n then false
       else approximate.contains n || "APPROX_".toList.isPrefixOf n.toList || "HLL_COUNT.".toList.isPrefixOf n.toList) = true ↔
      b = false ∧ (Fresh n ∨ Approx n) := by
    have h := @prefix_disjoint n
    have g := @approximate_prefix n
    have p := (List.contains_iff_mem (a := n) (l := perRow)).trans (per_row_iff n)
    have q := List.contains_iff_mem (a := n) (l := approximate)
    have r := List.contains_iff_mem (a := n) (l := stable)
    have s := List.contains_iff_mem (a := n) (l := ordered)
    unfold Approx at *
    grind only
  exact step _ _

theorem hard_iff (e : Trace) :
    hard e = true ↔
      (∃ c ∈ e.calls, byWindow c = false ∧ (Fresh (base c.name) ∨ Approx (base c.name))) ∨
      (∃ s ∈ e.samples, s ≠ .absent) ∨ e.system = true := by
  simp [hard, List.any_eq_true, call_iff, or_assoc]

/-- State obligations independently of whether any blocker string was emitted. -/
def Clear (e : Trace) (same : Bool) : Prop :=
  (∀ c ∈ e.calls, byWindow c = false → ¬ Fresh (base c.name) ∧ ¬ Approx (base c.name)) ∧
  (∀ s ∈ e.samples, s = .absent) ∧ e.system = false ∧
  (e.limit = true → e.ordered = true) ∧
  (e.constructed = true →
    e.unsupported = false ∧ (same = false → e.arrayTie = false)) ∧
  (0 < e.innerLimits → e.unsupported = false ∧ (same = false → e.limitTie = false)) ∧
  (e.calls.any byWindow = true →
    e.windowUnsupported = false ∧ (same = false → e.windowTie = false)) ∧
  (same = false → e.calls.any tieCall = false)

theorem clear_iff (e : Trace) (same : Bool) : blocked e same = false ↔ Clear e same := by
  have h : hard e = false ↔
      (∀ c ∈ e.calls, byWindow c = false → ¬ Fresh (base c.name) ∧ ¬ Approx (base c.name)) ∧
      (∀ s ∈ e.samples, s = .absent) ∧ e.system = false := by
    rw [← Bool.not_eq_true,hard_iff]
    simp [not_or]
  unfold Clear
  rw [← and_assoc, ← and_assoc, and_assoc (a := ∀ c ∈ e.calls, _), ← h]
  simp only [blocked, Bool.or_eq_false_iff]
  grind

#print axioms per_row_iff
#print axioms prefix_disjoint
#print axioms approximate_prefix
#print axioms call_iff
#print axioms hard_iff
#print axioms clear_iff

/-- For non-window calls the scanner cannot divert a fresh draw or
    approximation to the window checker. -/
theorem nonwindow {e : Trace} {c : Call} {same : Bool}
    (clear : Clear e same) (seen : c ∈ e.calls) (plain : c.over = false) :
    ¬ Fresh (base c.name) ∧ ¬ Approx (base c.name) :=
  clear.1 c seen (by simp [byWindow,plain])

theorem no_fresh_key {e : Trace} {c : Call} {same : Bool}
    (clear : Clear e same) (seen : c ∈ e.calls) (plain : c.over = false) :
    c.name ≠ "KEYS.NEW_KEYSET" ∧ c.name ≠ "SAFE.KEYS.NEW_KEYSET" := by
  have h := (nonwindow clear seen plain).1
  constructor <;> intro hn <;> apply h <;> rw [hn] <;>
    exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inl rfl))))

variable {α : Type} [DecidableEq α]

/-- Check both sides against the recomputed blocker predicate. Diagnostic
    strings on unsuccessful paths are outside the success projection. -/
def verify (l r : RustSqlx.Prepared) (x y : Option α) (o : Options) (a b : Side)
    (out : List String) (left right : Trace) (same : Bool) :=
  recheck l r x y o a b out &&
  (a.blockers.isEmpty == !blocked left same) &&
  (b.blockers.isEmpty == !blocked right same)

theorem checked {l r : RustSqlx.Prepared} {x y : Option α} {o : Options} {a b : Side}
    {out : List String} {left right : Trace} {same : Bool}
    (ok : verify l r x y o a b out left right same = true) :
    Clear left same ∧ Clear right same ∧ recheck l r x y o a b out = true := by
  simp only [verify,Bool.and_eq_true,beq_iff_eq] at ok
  obtain ⟨⟨passed,h₁⟩,h₂⟩ := ok
  have h := passed
  simp only [recheck,Bool.and_eq_true,beq_iff_eq] at h
  obtain ⟨_,_,_,_,_,_,_,_,⟨_,_,_,_,ha,hb,_⟩,_⟩ := (route_iff ..).mp h.1
  simp [ha,hb] at h₁ h₂
  exact ⟨(clear_iff ..).mp h₁, (clear_iff ..).mp h₂, passed⟩

theorem checked_calls {l r : RustSqlx.Prepared} {x y : Option α} {o : Options} {a b : Side}
    {out : List String} {left right : Trace} {same : Bool}
    (ok : verify l r x y o a b out left right same = true)
    {c : Call} (seen : c ∈ left.calls ∨ c ∈ right.calls) (plain : c.over = false) :
    ¬ Fresh (base c.name) ∧ ¬ Approx (base c.name) := by
  obtain ⟨hl,hr,_⟩ := checked ok
  exact seen.elim (fun h => nonwindow hl h plain) (fun h => nonwindow hr h plain)

private def q : RustSqlx.Prepared := ⟨"SELECT ${v}",[],true,[],[]⟩
private def side : Side := ⟨some false,[],[],none⟩
private def test (left right : Trace) (same := true) :=
  verify q q (some 0) (some 0) ⟨false,true⟩ side side [assumption] left right same

#guard test {} {}
#guard !test {calls := [{name := "KEYS.NEW_KEYSET"}]} {}
#guard !test {} {calls := [{name := "SAFE.KEYS.NEW_KEYSET"}]}
#guard !test {calls := [{name := "AEAD.ENCRYPT"}]} {}
#guard !test {} {calls := [{name := "AI.GENERATE"}]}
#guard !test {} {calls := [{name := "SAFE.KEYS.ROTATE_KEYSET"}]}
#guard !test {} {calls := [{name := "APPROX_FUTURE"}]}
#guard !test {samples := [.derived]} {}
#guard !test {} {samples := [.pipe]}
#guard !test {system := true} {}
#guard !test {} {constructed := true, unsupported := true}
#guard !test {constructed := true, arrayTie := true} {} false
#guard test {constructed := true, arrayTie := true} {} true
#guard !test {} {innerLimits := 1, unsupported := true}
#guard !test {limit := true} {}
#guard !test {calls := [{name := "ROW_NUMBER", over := true}], windowUnsupported := true} {}
#guard !test {} {calls := [{name := "ANY_VALUE"}]} false
#guard test {} {calls := [{name := "ANY_VALUE"}]} true

#print axioms nonwindow
#print axioms no_fresh_key
#print axioms checked
#print axioms checked_calls

end VolatilityGate
