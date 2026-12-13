import VerdictRecheck

namespace PredicateVerdict
open JoinTrial.NullTruth

/-- Resolved, single-source Boolean SELECT. All output expressions are
    eligible. The source key includes the input column binding. -/
structure Select where
  source : String
  condition : Option Expr
  columns : List (String × Expr)

def Select.shape (q : Select) := (q.source, q.columns.map Prod.fst)
def Select.filter (q : Select) := q.condition.getD unconditional
def Select.slots (q : Select) := q.filter :: q.columns.map Prod.snd

def Select.run (db : String → List Row) (q : Select) :=
  let input := (db q.source).filter fun r => holds (q.filter.eval r)
  (q.columns.map Prod.fst, input.map fun r => q.columns.map fun c => c.2.eval r)

/-- Reconstruct both slot streams before checking the submitted pairs.
    Compact texts are arbitrary. Their equality cannot override a shape mismatch. -/
def bound (l r : Select) (lt rt : String) (w : Pair) (cols : List Pair) :=
  let submitted := (w :: cols).map fun p => (p.left,p.right)
  align l.shape r.shape lt rt l.slots r.slots == some submitted &&
    (w :: cols).all fun p => !p.slot.identical || decide (p.left = p.right)

theorem recover {l r : Select} {lt rt : String} {w : Pair} {cols : List Pair}
    (ok : bound l r lt rt w cols = true) :
    l.shape = r.shape ∧ l.slots = w.left :: cols.map Pair.left ∧
      r.slots = w.right :: cols.map Pair.right := by
  obtain ⟨h,_⟩ := Bool.and_eq_true_iff.mp ok
  obtain ⟨s,a,b⟩ := aligned_slots (beq_iff_eq.mp h)
  exact ⟨s, by simpa [List.map_map, Function.comp_def] using a.symm,
    by simpa [List.map_map, Function.comp_def] using b.symm⟩

theorem run_slots {q : Select} {w : Pair} {cols : List Pair} {side : Pair → Expr}
    (slots : q.slots = side w :: cols.map side) (db : String → List Row) :
    q.run db = (q.columns.map Prod.fst, query side w cols (db q.source)) := by
  obtain ⟨cond,values⟩ := List.cons.inj slots
  simp only [Select.run, query, cond, Prod.mk.injEq, true_and]
  apply List.map_congr_left
  intro row _
  simpa [List.map_map, Function.comp_def] using congrArg (List.map (Expr.eval row)) values

def validate (l r : Select) (lt rt : String) (base : List String) (nan : String)
    (w : Pair) (cols : List Pair) :=
  if bound l r lt rt w cols then recheck base nan w cols else none

theorem checked_select {l r : Select} {lt rt nan : String} {base out : List String}
    {w : Pair} {cols : List Pair} (ok : validate l r lt rt base nan w cols = some out)
    (db : String → List Row) :
    l.run db = r.run db ∧
    ∀ c ∈ cols, c.left ≠ c.right →
      ∃ p, c.slot.row false = some p ∧ nan ∈ out ∧
        ∀ t ∈ c.slot.labels ++ p.premises ++ p.notes, t ∈ out := by
  unfold validate at ok
  split at ok
  case isFalse => contradiction
  next binding =>
    obtain ⟨shape,a,b⟩ := recover binding
    obtain ⟨source,names⟩ := Prod.mk.inj shape
    obtain ⟨eq,report⟩ := checked_query ok (db r.source)
    constructor
    · rw [run_slots (side := Pair.left) (w := w) (cols := cols) a,
          run_slots (side := Pair.right) (w := w) (cols := cols) b, source, names, eq]
    · intro c mem diff
      have identity := List.all_eq_true.mp (Bool.and_eq_true_iff.mp binding).2 c
        (List.mem_cons_of_mem w mem)
      exact report c mem (by simpa [diff] using identity)

def alignedReplay (l r : Select) (w : Pair) (cols : List Pair)
    (expected : Option (List String)) :=
  bound l r "" "" w cols && replayed w cols expected &&
    validate l r "" "" [] "NaN" w cols == expected

private def root : Select := ⟨"t",none,[("a",.col 0),("b",.col 1)]⟩
private def keep := observed .whereSlot true true true true true unconditional unconditional
private def col (i : Nat) := observed .projection true true true true true (.col i) (.col i)

example : validate root root "" "" [] "" keep [col 0,col 1] = some [] := by decide
example : bound root { root with source := "u" } "" "" keep [col 0,col 1] = false := by decide
example : bound root { root with columns := [("b",.col 0),("a",.col 1)] }
    "" "" keep [col 0,col 1] = false := by decide
example : bound root root "" "" keep [col 1,col 0] = false := by decide
example : bound root root "" "" keep [col 0] = false := by decide

#print axioms recover
#print axioms run_slots
#print axioms checked_select
end PredicateVerdict
