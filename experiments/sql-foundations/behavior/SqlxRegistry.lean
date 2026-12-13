import SqlxBinding
import AdmissionClassification

/- Development-only check of a static SQLX assessment. The proposed
   decomposition records literal text and exact interpolation positions
   independently of replace. Upstream registry completeness is still open. -/
namespace RustSqlx
open RustAdmission ProofAdmission

inductive Piece where
  | literal (text : String)
  | ref (key original : String) (ticks : Bool)

def Piece.masked : Piece → String
  | .literal s => s
  | .ref k _ ticks => if ticks then quoted k else k

def Piece.raw : Piece → String
  | .literal s => s
  | .ref _ s _ => s

def Piece.valid (names : Entries) : Piece → Bool
  | .literal _ => true
  | .ref k s _ => names.lookup k == some s

structure Row where
  label : String
  kind : Kind
  pieces : List Piece

def Row.original (e : Row) := String.join (e.pieces.map Piece.raw)

/-- Recreate the effective HashMap lookup for the given iteration order.
    Any input order is allowed, including one that overwrites a fact. -/
def registry (names : Entries) (rows : List Row) : Registry :=
  fun t => (rows.reverse.map fun e => (restore names e.label, e.kind)).lookup t

def verify (l r : Prepared) (note : String) (rows : List Row) : Bool :=
  pair l r && staticQuery l && staticQuery r && l.targets == r.targets &&
  l.names.all (fun p => !p.1.isEmpty) &&
  rows.all fun e =>
    String.join (e.pieces.map Piece.masked) == e.label &&
    e.pieces.all (Piece.valid l.names) &&
    restore l.names e.label == e.original &&
    (e.original == note) == (e.label == note) &&
    registry l.names rows e.original == some e.kind

theorem same_inputs {l r : Prepared} {note : String} {rows : List Row}
    (ok : verify l r note rows = true) :
    l.blocks = [] ∧ r.blocks = [] ∧ l.dynamic = false ∧ r.dynamic = false ∧
    l.names ≠ [] ∧ l.names = r.names ∧ l.targets = r.targets ∧
    ∀ (α : Type) (tables : Catalog α), bindings tables l.targets = bindings tables r.targets := by
  simp only [verify, Bool.and_eq_true, pair_iff, static_iff, beq_iff_eq] at ok
  obtain ⟨⟨⟨⟨⟨⟨_,names,_⟩,hl⟩,hr⟩,targets⟩,_⟩,_⟩ := ok
  exact ⟨hl.2.2,hr.2.2,hl.2.1,hr.2.1,hl.1,names,targets,by simp [targets]⟩

theorem restored {l r : Prepared} {note : String} {rows : List Row} {e : Row}
    (ok : verify l r note rows = true) (mem : e ∈ rows) :
    String.join (e.pieces.map Piece.masked) = e.label ∧
    (∀ k s b, Piece.ref k s b ∈ e.pieces → r.names.lookup k = some s) ∧
    restore r.names e.label = e.original ∧
    (e.original = note ↔ e.label = note) ∧
    registry l.names rows e.original = some e.kind := by
  have names := (same_inputs ok).2.2.2.2.2.1
  rw [← names]
  have row := List.all_eq_true.mp (Bool.and_eq_true_iff.mp ok).2 e mem
  simp only [Bool.and_eq_true, List.all_eq_true, beq_iff_eq] at row
  obtain ⟨⟨⟨⟨masked,valid⟩,orig⟩,special⟩,kind⟩ := row
  refine ⟨masked,fun k s b h => ?_,orig,?_,kind⟩
  · simpa [Piece.valid] using valid _ h
  · simpa using congrArg (· = true) special

theorem collision_refused {l r : Prepared} {note : String} {rows : List Row} {a b : Row}
    (ha : a ∈ rows) (hb : b ∈ rows) (clash : restore l.names a.label = restore l.names b.label)
    (different : a.kind ≠ b.kind) : verify l r note rows = false := by
  apply Bool.eq_false_iff.mpr
  intro ok
  have names := (same_inputs ok).2.2.2.2.2.1
  rw [names] at clash
  obtain ⟨_,_,ra,_,ka⟩ := restored ok ha
  obtain ⟨_,_,rb,_,kb⟩ := restored ok hb
  rw [ra,rb] at clash
  exact different (Option.some.inj (ka.symm.trans (clash.symm ▸ kb)))

/-- Even a fact restored from a quoted name on the other side of
    the pair needs authorization for a non-identity observation. -/
theorem checked_fact {l r : Prepared} {note : String} {rows : List Row} {e : Row}
    {p : Policy} {a : RustAdmission.Input} {s : Signals} {labels : List String}
    (ok : verify l r note rows = true) (mem : e ∈ rows)
    (fact : e.kind = .DeclaredFact) (real : e.label ≠ note)
    (used : restore r.names e.label ∈ labels) (distinct : s.sameQuery = false)
    (pass : admitUse p {a with premises := classify s (registry l.names rows) note labels}
      = true) : p.facts = true := by
  obtain ⟨_,_,orig,special,kind⟩ := restored ok mem
  rw [orig] at used
  rw [fact] at kind
  have all := ((classified_iff ..).mp pass).2.2.2.2.2.2
  exact fact_needs_authority ((premises_iff ..).mpr all) used kind
    (fun h => real (special.mp h)) distinct

#print axioms same_inputs
#print axioms restored
#print axioms collision_refused
#print axioms checked_fact
end RustSqlx
