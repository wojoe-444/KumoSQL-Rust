import VolatilityProof
import DeadlineProof
import TieProof

/- Model of smt::checked_forms and its use in prove_queries_with_keys.

   Each side first passes input_checks::check (set quantifiers, declared
   columns, floating-point reductions). The keyed nondeterminism gate then runs
   on the forms the proof will compare (the FD-rewritten forms when a rewrite
   applied). Finally the output arity and, when names are compared, the output
   labels must agree. The result then passes through deadline settlement.

   The scanner flags, traces and output labels are inputs read from the AST.
   The trace semantics come from VolatilityGate, ties from TieGate and time from
   ProverTime. This module only composes them. -/
namespace InputGate
open VolatilityGate

/-- What input_checks::check and output_columns observe on one side. -/
structure Side where
  invalidSet : Bool := false
  missing : Bool := false
  nonExact : Bool := false
  unresolved : Bool := false
  sensitive : Bool := false
  /-- The nondeterminism trace of the form the proof compares. -/
  trace : Trace := {}
  outputs : Option (List String) := none
  /-- Positions whose implicit label could not be validated against a declared column. -/
  unresolvedLabels : List Nat := []

/-- input_checks::check: an error, or whether only a structural proof may succeed. -/
def scan (s : Side) : Option Bool :=
  if s.invalidSet || s.missing then none else some (s.nonExact || (s.unresolved && s.sensitive))

inductive Gate where
  | refused
  | different
  | accepted (structuralOnly : Bool)
  deriving DecidableEq

def named (xs : List String) : Bool := xs.all (· != "")

def labelGate (names : Bool) (l r : Side) (so : Bool) : Gate :=
  match l.outputs, r.outputs with
  | some ln, some rn =>
    if ln.length != rn.length then .different
    else if names && named ln && named rn && ln != rn then
      if ((ln.zip rn).zipIdx.any fun ((a, b), i) =>
          a != b && (l.unresolvedLabels.contains i || r.unresolvedLabels.contains i)) then .refused
      else .different
    else .accepted so
  | _, _ => .accepted so

/-- checked_forms in the order Rust runs it. -/
def gate (same names : Bool) (l r : Side) : Gate :=
  match scan l, scan r with
  | some a, some b =>
    if blocked l.trace same || blocked r.trace same then .refused
    else labelGate names l r (a || b)
  | _, _ => .refused

/-- Output shapes the gate accepts: equal arity, and equal labels when both
    sides name every column and names are compared. -/
def Compatible (names : Bool) (l r : Side) : Prop :=
  ∀ ln rn, l.outputs = some ln → r.outputs = some rn →
    ln.length = rn.length ∧ (names = true → named ln = true → named rn = true → ln = rn)

def ScanOk (s : Side) : Prop := s.invalidSet = false ∧ s.missing = false

theorem scan_iff (s : Side) (b : Bool) :
    scan s = some b ↔ ScanOk s ∧ b = (s.nonExact || (s.unresolved && s.sensitive)) := by
  unfold scan ScanOk
  cases s.invalidSet <;> cases s.missing <;> simp [eq_comm]

theorem label_accepted (names : Bool) (l r : Side) (so so' : Bool)
    (h : labelGate names l r so = .accepted so') : Compatible names l r ∧ so' = so := by
  unfold labelGate at h
  split at h
  · rename_i ln rn hl hr
    split at h
    · cases h
    · split at h
      · split at h <;> cases h
      · rename_i len nm
        cases h
        refine ⟨fun a b ha hb => ?_, rfl⟩
        rw [hl] at ha; rw [hr] at hb; cases ha; cases hb
        simp only [bne_iff_ne, ne_eq, Decidable.not_not] at len
        refine ⟨len, fun hn hl' hr' => ?_⟩
        simp only [hn, hl', hr', Bool.true_and, bne_iff_ne, ne_eq, Decidable.not_not] at nm
        exact nm
  · rename_i x
    cases h
    exact ⟨fun ln rn hl hr => absurd hr (x ln rn hl), rfl⟩

/-- VP-03.O1 and proof.input: an accepted pair passed every input gate. -/
theorem accepted_iff (same names : Bool) (l r : Side) (so : Bool)
    (h : gate same names l r = .accepted so) :
    ScanOk l ∧ ScanOk r ∧ Clear l.trace same ∧ Clear r.trace same ∧ Compatible names l r ∧
      so = (l.nonExact || (l.unresolved && l.sensitive) || (r.nonExact || (r.unresolved && r.sensitive))) := by
  unfold gate at h
  split at h
  · rename_i a b ha hb
    obtain ⟨okl, rfl⟩ := (scan_iff l a).mp ha
    obtain ⟨okr, rfl⟩ := (scan_iff r b).mp hb
    split at h
    · cases h
    · rename_i nb
      simp only [Bool.or_eq_true, not_or, Bool.not_eq_true] at nb
      obtain ⟨comp, rfl⟩ := label_accepted names l r _ _ h
      exact ⟨okl, okr, (clear_iff _ _).mp nb.1, (clear_iff _ _).mp nb.2, comp, rfl⟩
  · cases h

/-- prove_queries_with_keys up to the proof attempt: a refusal or a shape
    difference replaces the candidate, and only accepted forms carry gates. -/
def attempt (same names : Bool) (l r : Side) (relies rewritten originals : Bool)
    (proof : ProverTime.Verdict) : ProverTime.Verdict × Option ProverTime.Gates :=
  match gate same names l r with
  | .accepted so => (proof, some ⟨so, relies, rewritten, originals⟩)
  | .different => ({ status := .different }, none)
  | .refused => ({}, none)

def run (s : ProverTime.Clock) (q : ProverTime.Request) (first : Nat) (ps : List ProverTime.Poll)
    (now : Nat) (same names : Bool) (l r : Side) (relies rewritten originals : Bool)
    (proof : ProverTime.Verdict) : ProverTime.Verdict × Bool :=
  let a := attempt same names l r relies rewritten originals proof
  ProverTime.parsed s q first ps now a.1 a.2

/-- proof.input: a settled proven or conditional verdict needs a live
    deadline, an accepted input gate on both sides and that status from the
    proof. The gate facts are those of accepted_iff. -/
theorem input_success {s : ProverTime.Clock} {q : ProverTime.Request} {first : Nat}
    {ps : List ProverTime.Poll} {n : Nat} {same names : Bool} {l r : Side}
    {relies rewritten originals : Bool} {proof : ProverTime.Verdict} {k : ProverTime.Status}
    (ok : ProverTime.Success k) (start : q.installedAt ≤ n) (first_le : first ≤ n)
    (order : ∀ t ∈ ProverTime.readsAll ps, t ≤ n)
    (h : (run s q first ps n same names l r relies rewritten originals proof).1.status = k) :
    ProverTime.Live s q n ∧ proof.status = k ∧ ∃ so, gate same names l r = .accepted so := by
  unfold run at h
  rw [ProverTime.parsed_iff _ _ _ _ _ _ _ _ ok start first_le order] at h
  cases g : gate same names l r <;> simp only [attempt, g] at h
  · rcases ok with rfl | rfl <;> cases h.2
  · rcases ok with rfl | rfl <;> cases h.2
  · exact ⟨h.1, h.2, _, rfl⟩

/-- Fallback to another evaluator needs accepted inputs, no structural-only
    reduction, no SQLX output-key premise and original inputs that pass again
    after an FD rewrite. -/
theorem input_fallback {s : ProverTime.Clock} {q : ProverTime.Request} {first : Nat}
    {ps : List ProverTime.Poll} {n : Nat} {same names : Bool} {l r : Side}
    {relies rewritten originals : Bool} {proof : ProverTime.Verdict}
    (h : (run s q first ps n same names l r relies rewritten originals proof).2 = true) :
    gate same names l r = .accepted false ∧ relies = false ∧ (rewritten = true → originals = true) := by
  unfold run at h
  cases g : gate same names l r <;> simp only [attempt, g, ProverTime.parsed] at h
  · split at h <;> cases h
  · split at h <;> cases h
  · split at h
    · cases h
    · obtain ⟨so, rl, _, _, rw⟩ := (ProverTime.fallback_iff _ _).mp h
      simp only at so rl rw
      exact ⟨so ▸ rfl, rl, rw⟩

/-- The composite obligation for the window sites of the left form (the
    gate's clauses for the right form are the same, so the statement applies
    to it by symmetry; accepted_calls covers calls on both forms): every
    order-sensitive window site of an accepted pair is deterministic on rows
    meeting its facts or is a listed same-tie-breaking premise. `faithful`
    binds the trace's window-tie flag to the tie report over the site list. -/
theorem accepted_deterministic {same names : Bool} {l r : Side} {so : Bool}
    (h : gate same names l r = .accepted so) {k : Nat} {sites : List TieGate.Site}
    (faithful : l.trace.windowTie = !(TieGate.findings k sites).isEmpty)
    (windows : l.trace.calls.any byWindow = true)
    {site : TieGate.Site} (mem : site ∈ sites) {le : TieGate.Row → TieGate.Row → Prop}
    {rows : List TieGate.Row} (tie : ∀ a b, le a b → le b a → TieGate.Agree site.cover a b)
    (valid : TieGate.Valid site rows) :
    TieGate.Deterministic le site rows ∨ site ∈ TieGate.premises same k sites := by
  obtain ⟨_, _, cl, _⟩ := accepted_iff same names l r so h
  refine TieGate.admitted ?_ mem tie valid
  cases same
  · have := (cl.2.2.2.2.2.2.1 windows).2 rfl
    rw [faithful] at this
    simpa [TieGate.tiesPass] using this
  · rfl

theorem accepted_calls {same names : Bool} {l r : Side} {so : Bool}
    (h : gate same names l r = .accepted so) {c : Call}
    (seen : c ∈ l.trace.calls ∨ c ∈ r.trace.calls) (plain : c.over = false) :
    ¬Fresh (base c.name) ∧ ¬Approx (base c.name) := by
  obtain ⟨_, _, hl, hr, _⟩ := accepted_iff same names l r so h
  exact seen.elim (fun m => nonwindow hl m plain) (fun m => nonwindow hr m plain)

/-- Negative control: a column count mismatch is never accepted, even when
    every other gate passes. -/
theorem arity_refuted (same names : Bool) :
    gate same names { outputs := some ["a"] } { outputs := some ["a", "b"] } = .different := by
  cases same <;> cases names <;> decide

/-- A tie-dependent call is refused unless ties are assumed broken alike. -/
theorem tie_refused :
    gate false false { trace := { calls := [{ name := "ANY_VALUE" }] } } {} = .refused ∧
    gate true false { trace := { calls := [{ name := "ANY_VALUE" }] } } {} = .accepted false := by
  decide

#print axioms scan_iff
#print axioms label_accepted
#print axioms accepted_iff
#print axioms input_success
#print axioms input_fallback
#print axioms accepted_deterministic
#print axioms accepted_calls
#print axioms arity_refuted
#print axioms tie_refused

end InputGate
