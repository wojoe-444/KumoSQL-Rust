import Front
import RustReadonly

namespace RustReadonly

/-- A path follows fields of Query, including recursive fields under
    containers and all variants of every reachable enum. -/
inductive Inside : Node → Prop where
  | root : Inside .Query
  | step {x y} : Inside x → y ∈ children x → Inside y

theorem no_statement_edge (x : Node) : .Statement ∉ children x := by
  cases x <;> decide

theorem no_nested_statement : ¬ Inside .Statement := by
  intro h
  cases h with
  | step _ edge => exact no_statement_edge _ edge

theorem shaped_all (q : Shape) : shaped q = true := by
  induction q <;> simp_all [shaped]

theorem detectors (events : List Tag) :
    (writes events = false ↔ ∀ e ∈ events, e = .query) ∧
    (dml events = false ↔ ∀ e ∈ events, e = .query) := by
  simp [writes,dml,List.any_eq_false]

def queryOnly : Root → Bool
  | .other => false
  | .query _ events => events.all (· == .query)

theorem front_agrees (chars limit : Nat) (nonblank : Bool) (parsed : Option (List Root)) :
    validate chars limit nonblank parsed =
      Front.allow chars limit nonblank (Front.single (parsed.map (List.map queryOnly))) := by
  apply Bool.eq_iff_iff.mpr
  rcases parsed with _ | (_ | ⟨(_ | _), (_ | _)⟩) <;>
    simp [validate, Front.permit_iff, shaped_all, queryOnly, List.all_eq_true,
      (detectors _).1, (detectors _).2] <;> grind

/-- The graph result is independent of how many statement events
    either visitor actually saw. This property excludes nested AST
    statements, not effects of evaluating an arbitrary function. -/
theorem accepted_iff (chars limit : Nat) (nonblank : Bool) (parsed : Option (List Root)) :
    validate chars limit nonblank parsed = true ↔
      nonblank = true ∧ chars ≤ limit ∧ ¬ Inside .Statement ∧
      ∃ q events, parsed = some [.query q events] ∧ ∀ e ∈ events, e = .query := by
  rw [front_agrees, Front.permit_iff]
  rcases parsed with _ | (_ | ⟨(_ | _), (_ | _)⟩) <;>
    simp [no_nested_statement, queryOnly, List.all_eq_true, and_assoc]

#print axioms no_statement_edge
#print axioms no_nested_statement
#print axioms shaped_all
#print axioms detectors
#print axioms front_agrees
#print axioms accepted_iff
end RustReadonly
