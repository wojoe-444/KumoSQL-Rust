import RustRegistry
import FloatGuardProof

namespace PremiseRegistry
open RustAdmission ProofAdmission

/-- The intended kinds of the public labels, independent of the insertion code. -/
def expected : List Row :=
  [(ERRORS_ASSUMPTION, .SuccessfulResultsScope),
   (CLOSED_EVALUATION_NOTE, .ClosedEvaluation),
   (NAN_ASSUMPTION, .NoNan),
   (FLOAT_AGGREGATION_ASSUMPTION, .FloatAggregationOrder),
   (SAME_TIE_BREAKING_ASSUMPTION, .SameTieBreaking),
   (ROUTINE_ASSUMPTION, .Routine),
   (EXACT_ARITHMETIC_ASSUMPTION, .ExactArithmetic),
   (OPERAND_ASSUMPTION, .ExactArithmetic),
   (ORDER_ASSUMPTION, .ExactArithmetic),
   (USING_ASSUMPTION, .NameResolution),
   (QUALIFIED_ASSUMPTION, .NameResolution),
   (FIXED_POINT_ASSUMPTION, .ExactArithmetic)]

def intended : Tag → Kind
  | .columns | .typed | .decimal => .DeclaredType
  | _ => .DeclaredFact

theorem fixed_kinds : fixed = expected := by rfl

theorem schema_kinds (tag : Tag) : (suffix tag).2 = intended tag := by
  cases tag <;> rfl

/-- Twelve trailing characters distinguish the column-list declaration
    from both row facts ending in "(declared)". This discriminator only
    proves separation. Registry lookup always requires full text equality. -/
def ending (s : String) := s.toList.reverse.take 12

def dynamicKind (k : List Char) : Option Kind :=
  if [.columns, .typed, .decimal].any (fun t => ending (suffix t).1 == k) then
    some .DeclaredType
  else if [.nonnull, .nonnan, .key, .scoped, .exempt, .foreignKey].any
      (fun t => ending (suffix t).1 == k) then some .DeclaredFact
  else none

theorem independent (e : Event) : dynamicKind (ending (row e).1) = some (intended e.1) := by
  have len : 12 ≤ (suffix e.1).1.toList.reverse.length := by
    cases e.1 <;> decide
  have cut : ending (row e).1 = ending (suffix e.1).1 := by
    change ((e.2.toList ++ (suffix e.1).1.toList).reverse.take 12) = _
    rw [List.reverse_append, List.take_append_of_le_length len]
    rfl
  rw [cut]
  cases e.1 <;> decide

def interpret (t : String) : Option Kind :=
  (dynamicKind (ending t)).or (if t = note then some .DeclaredFact else expected.lookup t)

set_option maxRecDepth 4096 in
set_option maxHeartbeats 1000000 in
theorem distinct_labels :
    (expected.map Prod.fst).Nodup ∧
    expected.all (fun r => r.1 != note && dynamicKind (ending r.1) == none &&
      interpret r.1 == some r.2) = true ∧ dynamicKind (ending note) = none := by decide

theorem note_write (es : List Event) : writes (some es) =
    fixed ++ (note, .DeclaredFact) :: es.map row := by rfl

theorem written_kind {schema : Schema} {r : Row} (mem : r ∈ writes schema) :
    interpret r.1 = some r.2 := by
  have fixed_ok (h : r ∈ fixed) : interpret r.1 = some r.2 := by
    rw [fixed_kinds] at h
    exact beq_iff_eq.mp (Bool.and_eq_true_iff.mp (List.all_eq_true.mp distinct_labels.2.1 r h)).2
  cases schema with
  | none => exact fixed_ok mem
  | some es =>
    rw [note_write, List.mem_append, List.mem_cons, List.mem_map] at mem
    rcases mem with h | rfl | ⟨e,_,rfl⟩
    · exact fixed_ok h
    · simp [interpret, distinct_labels.2.2]
    · rw [interpret, independent, Option.some_or]
      exact congrArg some (schema_kinds e.1).symm

theorem fold_lookup (rs : List Row) (r : Registry) (t : String)
    (valid : ∀ x ∈ rs, interpret x.1 = some x.2) :
    rs.foldl put r t = if t ∈ rs.map Prod.fst then interpret t else r t := by
  induction rs generalizing r with
  | nil => simp
  | cons e rs ih =>
    rw [List.foldl_cons, ih _ (fun x mem => valid x (List.mem_cons_of_mem _ mem))]
    by_cases later : t ∈ rs.map Prod.fst
    · simp [later]
    by_cases equal : t = e.1
    · subst t
      simp [later, put, valid e (by simp)]
    · simp [later, equal, put]

/-- Arbitrary ordering and duplicate writes cannot change the kind. -/
theorem registered (schema : Schema) (t : String) (k : Kind) :
    build schema t = some k ↔ (t,k) ∈ writes schema := by
  rw [build, fold_lookup _ _ _ (fun _ => written_kind)]
  constructor
  · split
    · rename_i mem
      obtain ⟨⟨u,v⟩,h,rfl⟩ := List.mem_map.mp mem
      simp only [written_kind h, Option.some.injEq]
      intro eq
      exact eq ▸ h
    · simp
  · intro h
    rw [if_pos (List.mem_map.mpr ⟨(t,k),h,rfl⟩)]
    exact written_kind h

theorem fixed_present (schema : Schema) {t : String} {k : Kind} (mem : (t,k) ∈ expected) :
    build schema t = some k := by
  apply (registered ..).mpr
  cases schema <;> simp [writes, fixed_kinds, mem]

theorem note_present (schema : Schema) :
    build schema note = if schema.isSome then some .DeclaredFact else none := by
  cases schema with
  | some es => exact (registered ..).mpr (by simp [note_write])
  | none =>
    have missing : note ∉ expected.map Prod.fst := by decide
    rw [build, fold_lookup _ _ _ (fun _ => written_kind)]
    simp [writes, fixed_kinds, missing]

theorem missing_label {schema : Schema} {p : Policy} {s : Signals} {a : Input}
    {labels : List String} {t : String} (mem : t ∈ labels)
    (missing : t ∉ (writes schema).map Prod.fst) :
    admitUse p {a with premises := classify s (build schema) note labels} = false := by
  apply missing_refused _ _ _ _ _ _ _ mem
  rw [build, fold_lookup _ _ _ (fun _ => written_kind), if_neg missing]

theorem event_origin {schema : Schema} {e : Event} {k : Kind}
    (found : build schema (row e).1 = some k) :
    k = intended e.1 ∧ ∃ es, schema = some es ∧
      ∃ actual ∈ es, (row actual).1 = (row e).1 ∧ intended actual.1 = k := by
  have mem := (registered ..).mp found
  have eq := written_kind mem
  simp only [interpret, independent, Option.some_or, Option.some.injEq] at eq
  refine ⟨eq.symm,?_⟩
  have other : ((row e).1,k) ∉ fixed := by
    rw [fixed_kinds]
    intro h
    have tail := (Bool.and_eq_true_iff.mp
      (Bool.and_eq_true_iff.mp (List.all_eq_true.mp distinct_labels.2.1 _ h)).1).2
    simp [independent] at tail
  have different : (row e).1 ≠ note := by
    intro h
    have dh := independent e
    rw [h, distinct_labels.2.2] at dh
    contradiction
  cases schema with
  | none => exact absurd mem other
  | some es =>
    rw [note_write, List.mem_append, List.mem_cons, List.mem_map] at mem
    obtain ⟨actual,h,hit⟩ := (mem.resolve_left other).resolve_left
      (fun wrong => different (congrArg Prod.fst wrong))
    have label := congrArg Prod.fst hit
    exact ⟨es,rfl,actual,h,label,
      (schema_kinds actual.1).symm.trans (congrArg Prod.snd hit)⟩

theorem type_origin {schema : Schema} {t : String}
    (found : build schema t = some .DeclaredType) :
    ∃ es, schema = some es ∧ ∃ actual ∈ es, (row actual).1 = t ∧
      (actual.1 = .columns ∨ actual.1 = .typed ∨ actual.1 = .decimal) := by
  have mem := (registered ..).mp found
  have other : (t,Kind.DeclaredType) ∉ fixed := by
    have h : Kind.DeclaredType ∉ fixed.map Prod.snd := by decide
    exact fun m => h (List.mem_map.mpr ⟨_,m,rfl⟩)
  cases schema with
  | none => exact absurd mem other
  | some es =>
    rw [note_write, List.mem_append, List.mem_cons, List.mem_map] at mem
    obtain ⟨actual,h,hit⟩ := (mem.resolve_left other).resolve_left (by simp)
    have label := congrArg Prod.fst hit
    have kind : intended actual.1 = .DeclaredType :=
      (schema_kinds actual.1).symm.trans (congrArg Prod.snd hit)
    refine ⟨es,rfl,actual,h,label,?_⟩
    cases eq : actual.1 <;> simp [eq, intended] at kind ⊢

/-- A label of fact form must correspond to an actual schema write and
    require authorization, even when the supplied schema trace is arbitrary. -/
theorem fact_policy {schema : Schema} {p : Policy} {s : Signals} {a : Input}
    {labels : List String} {e : Event} (mem : (row e).1 ∈ labels)
    (fact : intended e.1 = .DeclaredFact) (distinct : s.sameQuery = false)
    (ok : admitUse p {a with premises := classify s (build schema) note labels} = true) :
    p.facts = true ∧ ∃ es, schema = some es ∧
      ∃ actual ∈ es, (row actual).1 = (row e).1 ∧ intended actual.1 = .DeclaredFact := by
  cases found : build schema (row e).1 with
  | none =>
    have fail := missing_refused p a s (build schema) note labels _ mem found
    rw [ok] at fail
    contradiction
  | some k =>
    obtain ⟨eq,origin⟩ := event_origin found
    rw [eq, fact] at found origin
    refine ⟨fact_needs_authority ((premises_iff ..).mpr
      ((classified_iff ..).mp ok).2.2.2.2.2.2) mem found ?_ distinct,origin⟩
    intro h
    have dh := independent e
    rw [h, distinct_labels.2.2] at dh
    contradiction

theorem nan_registered (schema : Schema) :
    build schema NAN_ASSUMPTION = some .NoNan :=
  fixed_present schema (by decide)

open FloatGuard

theorem guarded_projection {schema : Schema} {l r : Trace} {p : Policy} {a : Input}
    {base out : List String} {cannotFail : Bool}
    {slots : List PredicateVerdict.Slot} {s : PredicateVerdict.Slot}
    (ok : PredicateVerdict.verdict base NAN_ASSUMPTION slots = some out) (mem : s ∈ slots)
    (kind : s.kind = .projection) (diff : s.identical = false)
    (hazard : Hazard l ∨ Hazard r) :
    admitUse p {a with
      premises := classify ⟨false,cannotFail,pairClear schema.isSome l r⟩ (build schema) note out} = false :=
  projection_blocked ok mem kind diff hazard (nan_registered schema)

theorem guarded_containment {schema : Schema} {l r : Trace} {p : Directional.Request}
    {report : Directional.Report} {shape : Directional.Shape}
    (hazard : Hazard l ∨ Hazard r) (mem : NAN_ASSUMPTION ∈ report.assumptions) :
    Directional.usable p (build schema) note
      (some {shape with noFloat := pairClear schema.isSome l r}) report = false :=
  containment_refused hazard mem (nan_registered schema)

#print axioms fixed_kinds
#print axioms schema_kinds
#print axioms independent
#print axioms distinct_labels
#print axioms note_write
#print axioms written_kind
#print axioms fold_lookup
#print axioms registered
#print axioms fixed_present
#print axioms note_present
#print axioms missing_label
#print axioms event_origin
#print axioms type_origin
#print axioms fact_policy
#print axioms nan_registered
#print axioms guarded_projection
#print axioms guarded_containment
end PremiseRegistry
