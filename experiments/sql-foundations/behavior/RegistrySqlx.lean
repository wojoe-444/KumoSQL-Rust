import RegistryProof
import SqlxRegistry

namespace PremiseRegistry
open RustAdmission ProofAdmission

abbrev Rows := List RustSqlx.Row

/-- Compare the proposed masked registry in both directions. Repeated
    schema writes need only one entry after HashMap construction. -/
def exactRows (s : Schema) (rows : Rows) :=
  (writes s).all (fun w => rows.any fun e => e.label == w.1 && e.kind == w.2) &&
  rows.all (fun e => build s e.label == some e.kind) &&
  decide (rows.map RustSqlx.Row.label).Nodup

/-- Reject even a same-kind collapse of two distinct masked keys.
    A substitution must leave the fixed labels and the general note alone. -/
def check (s : Schema) (l r : RustSqlx.Prepared) (rows : Rows) :=
  exactRows s rows &&
  (rows.all fun a => rows.all fun b =>
    RustSqlx.restore l.names a.label != RustSqlx.restore l.names b.label || a.label == b.label) &&
  ((note :: expected.map Prod.fst).all fun t => RustSqlx.restore l.names t == t) &&
  RustSqlx.verify l r note rows

theorem exact_iff {s : Schema} {rows : Rows} (ok : exactRows s rows = true)
    (t : String) (k : Kind) :
    build s t = some k ↔ ∃ e ∈ rows, e.label = t ∧ e.kind = k := by
  simp only [exactRows, Bool.and_eq_true] at ok
  obtain ⟨⟨cover,sound⟩,_⟩ := ok
  constructor
  · intro h
    have found := List.all_eq_true.mp cover (t,k) ((registered ..).mp h)
    simpa only [List.any_eq_true, Bool.and_eq_true, beq_iff_eq] using found
  · rintro ⟨e,mem,rfl,rfl⟩
    exact beq_iff_eq.mp (List.all_eq_true.mp sound _ mem)

theorem collision {s : Schema} {rows : Rows} {l r : RustSqlx.Prepared} {a b : RustSqlx.Row}
    (ha : a ∈ rows) (hb : b ∈ rows) (different : a.label ≠ b.label)
    (clash : RustSqlx.restore l.names a.label = RustSqlx.restore l.names b.label) :
    check s l r rows = false := by
  apply Bool.eq_false_iff.mpr
  intro ok
  simp only [check, Bool.and_eq_true] at ok
  have separate := List.all_eq_true.mp (List.all_eq_true.mp ok.1.1.2 _ ha) _ hb
  simp [clash, different] at separate

theorem transfer {s : Schema} {rows : Rows} {l r : RustSqlx.Prepared} {t : String} {k : Kind}
    (ok : check s l r rows = true) (known : build s t = some k) :
    RustSqlx.registry l.names rows (RustSqlx.restore r.names t) = some k ∧
    (RustSqlx.restore r.names t = note ↔ t = note) := by
  simp only [check, Bool.and_eq_true] at ok
  obtain ⟨e,mem,rfl,rfl⟩ := (exact_iff ok.1.1.1 _ _).mp known
  obtain ⟨_,_,restored,special,kind⟩ := RustSqlx.restored ok.2 mem
  rw [restored]
  exact ⟨kind,special⟩

theorem restored_fact {es : List Event} {e : Event} {l r : RustSqlx.Prepared} {rows : Rows}
    {p : Policy} {a : Input} {signals : Signals} {labels : List String}
    (ok : check (some es) l r rows = true) (mem : e ∈ es) (fact : intended e.1 = .DeclaredFact)
    (used : RustSqlx.restore r.names (row e).1 ∈ labels) (distinct : signals.sameQuery = false)
    (pass : admitUse p {a with
      premises := classify signals (RustSqlx.registry l.names rows) note labels} = true) :
    p.facts = true := by
  have known : build (some es) (row e).1 = some .DeclaredFact := by
    rw [registered, note_write, List.mem_append, List.mem_cons, List.mem_map]
    exact .inr (.inr ⟨e,mem,Prod.ext rfl ((schema_kinds _).trans fact)⟩)
  obtain ⟨kind,special⟩ := transfer ok known
  refine fact_needs_authority ((premises_iff ..).mpr
    ((classified_iff ..).mp pass).2.2.2.2.2.2) used kind ?_ distinct
  intro h
  have dh := independent e
  rw [special.mp h, distinct_labels.2.2] at dh
  contradiction

open FloatGuard

theorem restored_projection {schema : Schema} {l r : RustSqlx.Prepared} {rows : Rows}
    {x y : Trace} {p : Policy} {a : Input} {base out : List String} {cannotFail : Bool}
    {slots : List PredicateVerdict.Slot} {s : PredicateVerdict.Slot}
    (ok : check schema l r rows = true)
    (verdict : PredicateVerdict.verdict base NAN_ASSUMPTION slots = some out) (mem : s ∈ slots)
    (kind : s.kind = .projection) (diff : s.identical = false)
    (hazard : Hazard x ∨ Hazard y) :
    admitUse p {a with
      premises := classify ⟨false,cannotFail,pairClear schema.isSome x y⟩
        (RustSqlx.registry l.names rows) note (out.map (RustSqlx.restore l.names))} = false := by
  obtain ⟨_,_,label,_⟩ := PredicateVerdict.projection_requires_value verdict mem kind diff
  have known := (transfer ok (nan_registered schema)).1
  simp only [check, Bool.and_eq_true] at ok
  have names := (RustSqlx.same_inputs ok.2).2.2.2.2.2.1
  rw [← names] at known
  have same : RustSqlx.restore l.names NAN_ASSUMPTION = NAN_ASSUMPTION :=
    beq_iff_eq.mp (List.all_eq_true.mp ok.1.2 _ (by decide))
  rw [same] at known
  exact rewrite_refused hazard (List.mem_map.mpr ⟨_,label,same⟩) known

/- Executable certificate controls. One key occurs in both quoted and
   bare form. Only the collision example supplies both rows at once. -/
private def input : RustSqlx.Prepared :=
  ⟨"SELECT * FROM _ref_", [], false, [("_ref_", "${ref('t')}")], [("_ref_", "t")]⟩

private def common : Rows :=
  ((note, Kind.DeclaredFact) :: expected).map fun e => ⟨e.1,e.2,[.literal e.1]⟩

private def sample (ticks : Bool) : Event :=
  (.nonnull, if ticks then "`_ref_`.x" else "_ref_.x")

private def proposed (ticks : Bool) : RustSqlx.Row :=
  ⟨(row (sample ticks)).1, .DeclaredFact,
    [.ref "_ref_" "${ref('t')}" ticks, .literal ".x is NOT NULL (declared)"]⟩

private def fixture := some [sample true]

#guard check fixture input input (proposed true :: common)
#guard !check fixture input input common
#guard !check fixture input input ({ proposed true with kind := .DeclaredType } :: common)
#guard !check fixture input input (proposed true :: proposed true :: common)
#guard !check fixture input input (proposed true :: proposed false :: common)

private def aliased := proposed true :: proposed false :: common
#guard RustSqlx.verify input input note aliased
#guard exactRows (some [sample true, sample false]) aliased
#guard !check (some [sample true, sample false]) input input aliased

#print axioms exact_iff
#print axioms collision
#print axioms transfer
#print axioms restored_fact
#print axioms restored_projection
end PremiseRegistry
