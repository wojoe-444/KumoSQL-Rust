import RustFloat
import ContainmentAdmission
import VerdictProof

namespace FloatGuard
open RustAdmission ProofAdmission

/-- A path to a FLOAT64 leaf or an unknown type in a constructor. -/
inductive Risky : Ty → Prop where
  | floating : Risky .floating
  | unknown : Risky .unknown
  | array {t} : Risky t → Risky (.array t)
  | range {t} : Risky t → Risky (.range t)
  | record {t ts} : t ∈ ts → Risky t → Risky (.record ts)

theorem any_field (ts : List Ty) :
    fieldRisk ts = true ↔ ∃ t ∈ ts, risk t = true := by
  induction ts with
  | nil => simp [fieldRisk]
  | cons t ts ih => simp [fieldRisk, ih]

theorem detected {t : Ty} (h : Risky t) : risk t = true := by
  induction h with
  | floating | unknown => rfl
  | array _ ih | range _ ih => exact ih
  | record mem _ ih => exact (any_field _).mpr ⟨_,mem,ih⟩

theorem justified (t : Ty) (h : risk t = true) : Risky t := by
  cases t with
  | floating => exact .floating
  | unknown => exact .unknown
  | scalar => contradiction
  | array t => exact .array (justified t h)
  | range t => exact .range (justified t h)
  | record ts =>
    obtain ⟨t,mem,ht⟩ := (any_field ts).mp h
    exact .record mem (justified t ht)
termination_by sizeOf t
decreasing_by
  all_goals subst_vars; simp_wf
  all_goals try omega
  have := List.sizeOf_lt_of_mem mem
  omega

def annotation : Event → Option Ty
  | .cast target => some target
  | .rangeLiteral element => some (.range element)
  | .array element => some (.array element)
  | .record fields => some (.record fields)
  | _ => none

theorem typed_event {e : Event} {t : Ty} (ann : annotation e = some t) :
    passes e = true ↔ ¬ Risky t := by
  have spec : Risky t ↔ risk t = true := ⟨detected, justified t⟩
  rw [spec]
  cases e <;> simp [annotation] at ann <;> subst t <;> simp [passes, risk]

theorem immediate_checks :
    passes .floating = false ∧ passes .parameter = false ∧
    passes .division = false ∧ passes .otherFactor = false := by decide

/-- These lists mark the boundary where separate SQL typing arguments are needed. -/
def reviewedCalls := ["COUNT", "COUNTIF", "MIN", "MAX", "SUM", "COALESCE", "IFNULL",
    "IF", "LOGICAL_AND", "LOGICAL_OR", "UPPER", "LOWER", "CONCAT", "LENGTH", "TRIM", "SUBSTR"]

def reviewedTypes := ["INT64", "NUMERIC", "BIGNUMERIC", "STRING", "BOOL", "BYTES",
    "DATE", "DATETIME", "TIME", "TIMESTAMP", "INTERVAL"]

theorem reviewed_call (name : String) : passes (.call name) = true ↔ name ∈ reviewedCalls := by
  simp only [passes, List.contains_iff_mem, reviewedCalls]

theorem reviewed_base (name : String) : baseOk name = true ↔ name ∈ reviewedTypes := by
  simp only [baseOk, List.contains_iff_mem, reviewedTypes]

theorem columns {table : Option (List (Option String))} (ok : tableOk table = true) :
    ∃ cols, table = some cols ∧ cols ≠ [] ∧
      ∀ c ∈ cols, ∃ name, c = some name ∧ name ∈ reviewedTypes ∧ name ≠ "FLOAT64" := by
  obtain ⟨cols,h,valid⟩ := (Option.any_eq_true ..).mp ok
  obtain ⟨nonempty,all⟩ := Bool.and_eq_true_iff.mp valid
  refine ⟨cols,h,by simpa using nonempty,?_⟩
  intro c mem
  obtain ⟨s,hs,allowed⟩ := (Option.any_eq_true ..).mp (List.all_eq_true.mp all c mem)
  refine ⟨s,hs,(reviewed_base s).mp allowed,?_⟩
  rintro rfl
  exact absurd allowed (by decide)

theorem visits {schema : Bool} {q : Trace} (ok : clear schema q = true) :
    schema = true ∧ (∀ table ∈ q.tables, tableOk table = true) ∧
      (∀ e ∈ q.visits, passes e = true) := by
  simpa [clear, List.all_eq_true, and_assoc] using ok

theorem both_sides (schema : Bool) (l r : Trace) :
    pairClear schema l r = true ↔ clear schema l = true ∧ clear schema r = true := by
  simp [pairClear]

/-- Any one of these witnesses suffices to keep the premise external. -/
inductive Hazard (q : Trace) : Prop where
  | typed {e t} : e ∈ q.visits → annotation e = some t → Risky t → Hazard q
  | call {name} : Event.call name ∈ q.visits → name ∉ reviewedCalls → Hazard q
  | direct {e} : e ∈ q.visits → e ∈ [.floating, .parameter, .division, .otherFactor] → Hazard q
  | missing : none ∈ q.tables → Hazard q
  | empty : some [] ∈ q.tables → Hazard q
  | column {cs c} : some cs ∈ q.tables → c ∈ cs →
      (∀ name ∈ reviewedTypes, c ≠ some name) → Hazard q

theorem no_hazard {schema : Bool} {q : Trace} (ok : clear schema q = true) : ¬ Hazard q := by
  obtain ⟨_,tables,events⟩ := visits ok
  intro h
  cases h with
  | typed mem ann bad => exact (typed_event ann).mp (events _ mem) bad
  | call mem bad => exact bad ((reviewed_call _).mp (events _ mem))
  | direct mem bad =>
    have pass := events _ mem
    simp only [List.mem_cons, List.not_mem_nil, or_false] at bad
    rcases bad with rfl | rfl | rfl | rfl <;> contradiction
  | missing mem => exact absurd (tables _ mem) (by decide)
  | empty mem => exact absurd (tables _ mem) (by decide)
  | column mem col bad =>
    obtain ⟨cs,eq,_,known⟩ := columns (tables _ mem)
    cases eq
    obtain ⟨name,hc,allowed,_⟩ := known _ col
    exact bad name allowed hc

theorem pair_blocked {schema : Bool} {l r : Trace} (h : Hazard l ∨ Hazard r) :
    pairClear schema l r = false := by
  apply Bool.eq_false_iff.mpr
  intro ok
  obtain ⟨left,right⟩ := (both_sides ..).mp ok
  exact h.elim (no_hazard left) (no_hazard right)

theorem rewrite_refused {schema : Bool} {l r : Trace} {p : Policy} {a : Input}
    {reg : Registry} {labels : List String} {note nan : String} {cannotFail : Bool}
    (h : Hazard l ∨ Hazard r) (mem : nan ∈ labels) (known : reg nan = some .NoNan) :
    admitUse p { a with
      premises := classify ⟨false,cannotFail,pairClear schema l r⟩ reg note labels } = false := by
  apply Bool.eq_false_iff.mpr
  intro ok
  have accepts := ((classified_iff ..).mp ok).2.2.2.2.2.2 nan mem
  simp [acceptsText, known, authorizedKind, pair_blocked h] at accepts

/-- The predicate path itself supplies the NaN premise when a projected
    value differs. Even authorizing row facts and error scope cannot waive it. -/
theorem projection_blocked {schema : Bool} {l r : Trace} {p : Policy} {a : Input}
    {reg : Registry} {base out : List String} {note nan : String} {cannotFail : Bool}
    {slots : List PredicateVerdict.Slot} {s : PredicateVerdict.Slot}
    (ok : PredicateVerdict.verdict base nan slots = some out) (mem : s ∈ slots)
    (kind : s.kind = .projection) (diff : s.identical = false)
    (h : Hazard l ∨ Hazard r) (known : reg nan = some .NoNan) :
    admitUse p { a with
      premises := classify ⟨false,cannotFail,pairClear schema l r⟩ reg note out } = false := by
  obtain ⟨_,_,label,_⟩ := PredicateVerdict.projection_requires_value ok mem kind diff
  exact rewrite_refused h label known

theorem containment_refused {schema : Bool} {l r : Trace} {p : Directional.Request}
    {reg : Registry} {report : Directional.Report} {note nan : String}
    {shape : Directional.Shape}
    (h : Hazard l ∨ Hazard r) (mem : nan ∈ report.assumptions) (known : reg nan = some .NoNan) :
    Directional.usable p reg note (some {shape with noFloat := pairClear schema l r}) report =
      false := by
  apply Bool.eq_false_iff.mpr
  intro ok
  have accepts := ((Directional.usable_iff ..).mp ok).2.2.2.2 nan mem
  simp [acceptsText, Directional.signals, known, authorizedKind, pair_blocked h] at accepts

#print axioms any_field
#print axioms detected
#print axioms justified
#print axioms typed_event
#print axioms immediate_checks
#print axioms reviewed_call
#print axioms reviewed_base
#print axioms columns
#print axioms visits
#print axioms both_sides
#print axioms no_hazard
#print axioms pair_blocked
#print axioms rewrite_refused
#print axioms projection_blocked
#print axioms containment_refused
end FloatGuard
