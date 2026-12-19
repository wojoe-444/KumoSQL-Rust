/-
  Controls for the nondeterminism specification (namespace `BqNondet`).

  Each listed source is a real source: in a small model of the built-ins, every construct the
  `Clean` predicates exclude has two outcomes that disagree. So no source can be dropped from
  the list, and the determinacy theorems are not vacuous: a clean query has an outcome, and
  per-statement calls agree only within one statement run.
-/
import BqNondetDeterminacy

namespace BqNondet

/-- An array value: the elements in order, written as decimal digits shifted by one. -/
def enc (l : List Nat) : Nat := l.foldl (fun acc x => acc * 10 + x + 1) 0

/-- Built-ins over `Nat`: `RAND` is volatile, `NOW` per-statement, `F` user-defined and every
    other function deterministic (the length of its arguments); `APPROX` is approximate,
    `ARRAY_AGG` ordered and every other aggregate counts its inputs; window functions number
    the rows. Keys are ordered by their first value. -/
def demo : Builtins Nat where
  fnClass f := if f = "RAND" then .volatile else if f = "NOW" then .perStatement
    else if f = "F" then .routine else .deterministic
  aggClass f _ := if f = "APPROX" then .approximate else if f = "ARRAY_AGG" then .ordered
    else .bag
  winClass _ := .positional
  scalar _ vs := some vs.length
  aggregate f vs := if f = "ARRAY_AGG" then some (enc vs) else some vs.length
  window _ l := some (List.range l.length)
  before a b := (a.headD none).getD 0 < (b.headD none).getD 0
  truthy v := v != 0
  null := 0
  ofBool b := if b then 1 else 0
  array := enc
  aggClass_perm _ _ _ _ := rfl
  bag_perm f l₁ l₂ h p := by
    by_cases ha : f = "ARRAY_AGG"
    · subst ha
      simp at h
    · simp only [ha, if_false]
      rw [p.length_eq]
  peers_perm _ _ _ _ _ h := by cases h

/-- A database: `t` holds two rows, `u` one, `one` one; the view `v` and the function `F`
    call `RAND`, and so does the `DEFAULT` of `u`. -/
def st0 : State Nat where
  tables n := if n = "t" then some [[0], [1]] else if n = "u" then some [[9]]
    else if n = "one" then some [[0]] else none
  defs :=
    { views := fun n => if n = "v" then some (.select (.rel "one") (.lit 1) [.call "RAND" []])
        else none
      functions := fun n => if n = "F" then some (.call "RAND" []) else none
      procedures := fun _ => none
      defaults := fun n => if n = "u" then some (.call "RAND" []) else none }

/-- A statement run in which `NOW()` is `n`. -/
def at_ (n : Nat) : Run Nat := ⟨fun _ _ => some n⟩

/-- One value for an expression on the empty row. -/
def ExprDet (B : Builtins Nat) (st : State Nat) (run : Run Nat) (e : Expr Nat) : Prop :=
  ∀ a b, Eval B st run [] [] e a → Eval B st run [] [] e b → a = b

/-- One bag of rows for a query. -/
def QueryDet (B : Builtins Nat) (st : State Nat) (run : Run Nat) (q : Query Nat) : Prop :=
  ∀ x y, EvalQ B st run [] q x → EvalQ B st run [] q y → x.Perm y

/-- One database, up to the order of stored rows, after a statement. -/
def StmtDet (B : Builtins Nat) (st : State Nat) (run : Run Nat) (s : Stmt Nat) : Prop :=
  ∀ o₁ o₂, Exec B run [] st s o₁ → Exec B run [] st s o₂ → Same o₁ o₂

theorem t_rows {out : List (Row Nat)} (p : out.Perm [[0], [1]]) :
    EvalQ demo st0 (at_ 0) [] (.rel "t") out :=
  .table rfl p

/-- `SELECT RAND()` over the one row of `one`. -/
theorem one_rand (v : Nat) :
    EvalQ demo st0 (at_ 0) [] (.select (.rel "one") (.lit 1) [.call "RAND" []]) [[v]] :=
  .select (.table rfl (List.Perm.refl _))
    (.keep .lit rfl (.cons (.volatile rfl .nil) .nil) .nil) (List.Perm.refl _)

-- Volatile functions.
theorem volatile_source : ¬ ExprDet demo st0 (at_ 0) (.call "RAND" []) := fun h =>
  absurd (h 0 1 (.volatile rfl .nil) (.volatile rfl .nil)) (by decide)

-- User-defined functions: the body runs on each call.
theorem routine_source : ¬ ExprDet demo st0 (at_ 0) (.call "F" []) := fun h =>
  absurd (h 0 1 (.routine rfl .nil rfl (.volatile rfl .nil))
    (.routine rfl .nil rfl (.volatile rfl .nil))) (by decide)

-- System variables.
theorem sys_source : ¬ ExprDet demo st0 (at_ 0) (.sys "current_job_id") := fun h =>
  absurd (h 0 1 .sys .sys) (by decide)

/-- Per-statement functions agree within one statement run, and differ between runs. -/
theorem perStatement_run :
    Eval demo st0 (at_ 0) [] [] (.call "NOW" []) 0 ∧
    Eval demo st0 (at_ 1) [] [] (.call "NOW" []) 1 :=
  ⟨.perStatement rfl .nil rfl, .perStatement rfl .nil rfl⟩

-- Table functions.
theorem tvf_source : ¬ QueryDet demo st0 (at_ 0) (.tvf "ML.GENERATE_TEXT" []) := fun h =>
  absurd (h [] [[0]] (.tvf .nil) (.tvf .nil)) (by decide)

-- TABLESAMPLE.
theorem sample_source : ¬ QueryDet demo st0 (at_ 0) (.sample (.rel "t")) := fun h =>
  absurd (h [] [[0]] (.sample (t_rows (List.Perm.refl _)) (by simp))
    (.sample (t_rows (List.Perm.refl _)) (by simp))) (by decide)

-- Approximate aggregates.
theorem approx_source : ¬ QueryDet demo st0 (at_ 0) (.agg (.rel "t") "APPROX" 0 []) := fun h =>
  absurd (h [[0]] [[1]] (.approx (t_rows (List.Perm.refl _)) rfl rfl)
    (.approx (t_rows (List.Perm.refl _)) rfl rfl)) (by decide)

-- Ordered aggregates without an `ORDER BY` read their inputs in any order.
theorem ordered_agg_source : ¬ QueryDet demo st0 (at_ 0) (.agg (.rel "t") "ARRAY_AGG" 0 []) :=
  fun h => absurd
    (h [[enc [0, 1]]] [[enc [1, 0]]]
      (.agg (t_rows (List.Perm.refl _)) (List.Perm.refl _) (by simp [Sorted, demo, key]) rfl
        (by simp [demo]) rfl)
      (.agg (t_rows (List.Perm.refl _)) (List.Perm.swap _ _ _) (by simp [Sorted, demo, key])
        rfl (by simp [demo]) rfl))
    (by decide)

-- `LIMIT` on rows in no defined order.
theorem limit_source : ¬ QueryDet demo st0 (at_ 0) (.limit (.rel "t") 1) := fun h =>
  absurd (h [[0]] [[1]] (.limit (t_rows (List.Perm.refl _)))
    (.limit (t_rows (List.Perm.swap _ _ _)))) (by decide)

-- `ORDER BY ... LIMIT` with tied keys: `[0]` and `[1]` tie on an empty key.
theorem tied_limit_source : ¬ QueryDet demo st0 (at_ 0) (.limit (.orderBy (.rel "t") []) 1) :=
  fun h => absurd
    (h [[0]] [[1]]
      (.limit (.orderBy (t_rows (List.Perm.refl _)) (List.Perm.refl _)
        (by simp [Sorted, demo, key])))
      (.limit (.orderBy (t_rows (List.Perm.refl _)) (List.Perm.swap _ _ _)
        (by simp [Sorted, demo, key]))))
    (by decide)

-- Positional window functions over tied rows.
theorem window_source : ¬ QueryDet demo st0 (at_ 0) (.window (.rel "t") "ROW_NUMBER" []) :=
  fun h => absurd
    (h [[0, 0], [1, 1]] [[1, 0], [0, 1]]
      (.window (t_rows (List.Perm.refl _)) (List.Perm.refl _) (by simp [Sorted, demo, key])
        rfl (List.Perm.refl _))
      (.window (t_rows (List.Perm.refl _)) (List.Perm.swap _ _ _)
        (by simp [Sorted, demo, key]) rfl (List.Perm.refl _)))
    (by decide)

-- `ARRAY(SELECT ...)` keeps an order the subquery does not define.
theorem array_source : ¬ ExprDet demo st0 (at_ 0) (.arr (.rel "t")) := fun h => by
  have a₁ : Eval demo st0 (at_ 0) [] [] (.arr (.rel "t")) (enc [0, 1]) :=
    Eval.arr (rows := [[0], [1]]) (vs := [0, 1]) (.table rfl (List.Perm.refl _)) rfl
  have a₂ : Eval demo st0 (at_ 0) [] [] (.arr (.rel "t")) (enc [1, 0]) :=
    Eval.arr (rows := [[1], [0]]) (vs := [1, 0]) (.table rfl (List.Perm.swap _ _ _)) rfl
  exact absurd (h _ _ a₁ a₂) (by decide)

-- A view runs its body each time it is read.
theorem view_source : ¬ QueryDet demo st0 (at_ 0) (.rel "v") := fun h =>
  absurd (h [[0]] [[1]] (.view rfl rfl (one_rand 0)) (.view rfl rfl (one_rand 1))) (by decide)

theorem u_after {a b : List (Row Nat)} (h : Same (st0.setTable "u" a) (st0.setTable "u" b)) :
    a.Perm b := by
  have := h.tables "u"
  simp only [State.setTable, if_pos] at this
  exact this

-- A `DEFAULT` expression runs for each inserted row.
theorem default_source :
    ¬ StmtDet demo st0 (at_ 0) (.insert "u" (.select (.rel "one") (.lit 1) [.lit 5]) true) :=
  fun h => by
    have src : EvalQ demo st0 (at_ 0) [] (.select (.rel "one") (.lit 1) [.lit 5]) [[5]] :=
      .select (.table rfl (List.Perm.refl _)) (.keep .lit rfl (.cons .lit .nil) .nil)
        (List.Perm.refl _)
    have fill : ∀ v, Fill demo st0 (at_ 0) "u" true [[5]] [[5, v]] := fun v =>
      RelFM.cons (o := some [5, v]) ⟨v, .some rfl (.volatile rfl .nil), rfl⟩ .nil
    have := u_after (h _ _ (.insert rfl src (fill 0)) (.insert rfl src (fill 1)))
    exact absurd this (by decide)

-- `FOR ... IN` runs its body over rows in an order the query does not define.
theorem forIn_source :
    ¬ StmtDet demo st0 (at_ 0) (.forIn (.rel "t") (.update "u" (.lit 1) 0 (.var 0))) := fun h => by
  have step : ∀ (st : State Nat) (x : Nat) (old : List (Row Nat)), st.tables "u" = some old →
      Exec demo (at_ 0) ([x] ++ []) st (.update "u" (.lit 1) 0 (.var 0))
        (st.setTable "u" (old.map fun r => r.set 0 x)) := by
    intro st x old ho
    refine .update ho ?_
    clear ho
    induction old with
    | nil => exact .nil
    | cons r rs ih =>
      exact RelFM.cons (o := some (r.set 0 x)) ⟨1, .lit, .inl ⟨rfl, x, .var rfl, rfl⟩⟩ ih
  have run : ∀ x y, [[x], [y]].Perm [[0], [1]] →
      Exec demo (at_ 0) [] st0 (.forIn (.rel "t") (.update "u" (.lit 1) 0 (.var 0)))
        ((st0.setTable "u" [[x]]).setTable "u" [[y]]) := fun x y p =>
    .forIn (t_rows p) (.cons (step st0 x [[9]] rfl)
      (.cons (step _ y [[x]] (by simp [State.setTable])) .nil))
  have := (h _ _ (run 0 1 (List.Perm.refl _)) (run 1 0 (List.Perm.swap _ _ _))).tables "u"
  simp [State.setTable, TabRel] at this

/-- The statement of the procedure `P`: insert a `RAND()` row into `u`. -/
def insertRand : Stmt Nat :=
  .insert "u" (.select (.rel "one") (.lit 1) [.call "RAND" []]) false

/-- `st0` with the procedure `P`. -/
def st1 : State Nat where
  tables := st0.tables
  defs := { st0.defs with procedures := fun n => if n = "P" then some insertRand else none }

-- A procedure runs its body on each `CALL`.
theorem procedure_source : ¬ StmtDet demo st1 (at_ 0) (.call "P") := fun h => by
  have q : ∀ v, EvalQ demo st1 (at_ 0) [] (.select (.rel "one") (.lit 1) [.call "RAND" []])
      [[v]] := fun _ =>
    .select (.table rfl (List.Perm.refl _))
      (.keep .lit rfl (.cons (.volatile rfl .nil) .nil) .nil) (List.Perm.refl _)
  have run : ∀ v, Exec demo (at_ 0) [] st1 (.call "P") (st1.setTable "u" ([[9]] ++ [[v]])) :=
    fun v => .call rfl
      (.insert rfl (q v) (RelFM.cons (o := some [v]) (show some [v] = some [v] from rfl) .nil))
  have := (h _ _ (run 0) (run 1)).tables "u"
  simp [State.setTable, TabRel] at this

/-- A clean query has an outcome, so `query_determinate` constrains real evaluations. -/
theorem clean_example :
    CleanQ demo st0 (at_ 0) (.select (.rel "t") (.lit 1) [.call "ABS" [.col 0]]) ∧
    EvalQ demo st0 (at_ 0) [] (.select (.rel "t") (.lit 1) [.call "ABS" [.col 0]]) [[1], [1]] :=
  ⟨.select (.rel fun _ h _ => by simp [st0] at h) .lit
      (.cons (.deterministic rfl (.cons .col .nil)) .nil),
   .select (t_rows (List.Perm.refl _))
      (.keep .lit rfl (.cons (.deterministic rfl (.cons (.col rfl) .nil) rfl) .nil)
        (.keep .lit rfl (.cons (.deterministic rfl (.cons (.col rfl) .nil) rfl) .nil) .nil))
      (List.Perm.refl _)⟩

#print axioms exec_determinate
#print axioms query_determinate
#print axioms query_exact
#print axioms expr_determinate

end BqNondet
