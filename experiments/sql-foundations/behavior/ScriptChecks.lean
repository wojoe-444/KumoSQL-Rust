import ScriptComposition

/-!
The checks `prove_statements` runs on top of the inner query proofs
(crates/kumosql-prover/src/statement_premises.rs and `statement_pair` in
crates/kumosql-prover/src/equivalence.rs), and their soundness.

ScriptComposition models the composition without these checks and shows, with
`types_matter`, `view_needs_universal`, `volatile_identical` and
`facts_invalidated`, that each premise it leaves to the caller is needed. Here
the modeled Rust check establishes those premises itself:

* `columns_agree`: a CREATE TABLE AS or CREATE VIEW pair is proven only when
  the written columns agree, names and types; an INSERT pair only when the
  types agree (it writes by position). The check is a parameter, sound on the
  databases that meet the facts it was given (`ColsSound`). Inferring column
  types needs the `types` feature of kumosql-prover; without it the check
  accepts fewer pairs, and a column whose type is unknown is refused
  (`colsSound_mono`, `colsSound_refuse`), so every result below holds for
  both builds.
* a CREATE VIEW pair is proven by the inner prover and the column check with
  no declared facts, so the stored definitions agree on every database.
* `statement_nondeterminism`: an identical pair of statements the prover does
  not read is proven only when the gate admits the statement, and the
  assumptions the gate records are part of the verdict (`GateSound`).
* `restrict`: the facts a pair's proof may use are the declared facts that no
  earlier statement of the script may have broken. A fact reads some tables;
  it is dropped when an earlier statement may replace one of them, or may
  change its rows and the fact is about more than column types. The writes of
  statements the prover does not read are Rust's over-approximation, a
  premise (`FrameOther`); the writes of the statements it reads are proved.

The remaining premises are the inner paths' own: a congruent semantics, sound
inner proofs under the facts they were given, query statements' result columns
(X-06, the query path) and declared facts that describe stored tables
(`Local`).
-/
namespace ScriptChecks
open ScriptComposition

/-- The relations a statement may write (`Writes`). -/
structure WSet where
  rows : List String := []
  schema : List String := []
  all : Bool := false

def WSet.union (w v : WSet) : WSet := ⟨w.rows ++ v.rows, w.schema ++ v.schema, w.all || v.all⟩

/-- Declared facts, by identifier: the tables each one reads, whether it is
    only about their column types (which survive row changes), and what it
    says about a database. -/
structure Facts (ι V Q : Type) where
  rels : ι → List String
  typeOnly : ι → Bool
  holds : ι → DB V Q → Prop

variable {ι V Q H S : Type}

/-- A fact survives writes `w` (`restrict`). -/
def kept (fx : Facts ι V Q) (w : WSet) (i : ι) : Bool :=
  !w.all && (fx.rels i).all fun t => !(w.schema.contains t) && (fx.typeOnly i || !(w.rows.contains t))

def keep (fx : Facts ι V Q) (w : WSet) (fs : List ι) : List ι := fs.filter (kept fx w)

def AllHold (fx : Facts ι V Q) (fs : List ι) (d : DB V Q) : Prop := ∀ i ∈ fs, fx.holds i d

def cols? (r : Option (Result V)) : Option (List Col) := r.map Result.cols

/-- Declared facts describe stored tables: a fact holds on a database that
    agrees on the tables it reads (on their column types, for a fact only
    about types). -/
def Local (fx : Facts ι V Q) : Prop :=
  ∀ i (d e : DB V Q),
    (∀ t ∈ fx.rels i, cols? (d.tables t) = cols? (e.tables t) ∧
      (fx.typeOnly i = false → d.tables t = e.tables t)) →
    fx.holds i d → fx.holds i e

/-- A step from `d` to `e` writes only what `w` says: a table outside
    `w.schema` keeps its column types, and outside `w.rows` too its rows. -/
def Frame (w : WSet) (d e : DB V Q) : Prop :=
  w.all = false → ∀ t, t ∉ w.schema →
    cols? (e.tables t) = cols? (d.tables t) ∧ (t ∉ w.rows → e.tables t = d.tables t)

/-- The writes of a statement: the shells' are read off the statement, the
    others' are Rust's over-approximation `wr`. -/
def writes (wr : S → WSet) : Stmt H Q S → WSet
  | .query _ => {}
  | .shell h _ => if h.kind = .insert then { rows := [h.target] } else { schema := [h.target] }
  | .other s => wr s

/-- `written` over-approximates what statements the prover does not read write. -/
def FrameOther (sem : Sem V Q S) (wr : S → WSet) : Prop :=
  ∀ s d e, sem.run s d (some e) → Frame (wr s) d e

theorem contains_iff (l : List String) (t : String) : l.contains t = true ↔ t ∈ l := by
  simp

theorem kept_union {fx : Facts ι V Q} {w v : WSet} {i : ι} (k : kept fx (w.union v) i = true) :
    kept fx w i = true ∧ kept fx v i = true := by
  simp only [kept, WSet.union, Bool.and_eq_true, Bool.not_eq_true', Bool.or_eq_false_iff,
    List.all_eq_true] at k ⊢
  obtain ⟨⟨a, b⟩, c⟩ := k
  refine ⟨⟨a, fun t m => ?_⟩, ⟨b, fun t m => ?_⟩⟩ <;>
  · have := c t m
    simp only [Bool.not_eq_true', Bool.or_eq_true, List.contains_append,
      Bool.or_eq_false_iff] at this ⊢
    exact ⟨by simp_all, by cases this.2 <;> simp_all⟩

theorem kept_step {fx : Facts ι V Q} (loc : Local fx) {w : WSet} {d e : DB V Q}
    (fr : Frame w d e) {i : ι} (k : kept fx w i = true) (h : fx.holds i d) : fx.holds i e := by
  simp only [kept, Bool.and_eq_true, Bool.not_eq_true', List.all_eq_true] at k
  obtain ⟨a, b⟩ := k
  refine loc i d e (fun t m => ?_) h
  have c := b t m
  simp only [Bool.not_eq_true', Bool.or_eq_true] at c
  obtain ⟨s, r⟩ := c
  have ns : t ∉ w.schema := fun x => by simp [x] at s
  obtain ⟨x, y⟩ := fr a t ns
  refine ⟨x.symm, fun o => (y ?_).symm⟩
  intro z
  cases r with
  | inl r => simp [o] at r
  | inr r => simp [z] at r

theorem frame_refl (w : WSet) (d : DB V Q) : Frame w d d := fun _ _ _ => ⟨rfl, fun _ => rfl⟩

theorem setTable_other {d : DB V Q} {t u : String} {r : Result V} (h : u ≠ t) :
    (d.setTable t r).tables u = d.tables u := by
  simp [DB.setTable, h]

/-- The statements the prover reads write what `writes` says. -/
theorem step_frame {sem : Sem V Q S} {wr : S → WSet} (fo : FrameOther sem wr)
    {s : Stmt H Q S} {d : DB V Q} {o : Outcome V Q} (x : Step sem s d o) :
    ∀ e out, o = some (e, out) → Frame (writes wr s) d e := by
  intro e out ho
  cases x with
  | query q d =>
    cases h : sem.eval q d <;> simp [h] at ho
    rw [← ho.1]; exact frame_refl _ _
  | shell h q d =>
    cases se : shellEffect sem h q d <;> simp [se] at ho
    obtain ⟨rfl, -⟩ := ho
    unfold shellEffect at se
    cases k : h.kind with
    | createView =>
      simp only [k] at se
      cases se
      intro _ t _
      exact ⟨rfl, fun _ => rfl⟩
    | createTable =>
      simp only [k] at se
      cases ev : sem.eval q d <;> simp [ev] at se
      subst se
      intro _ t nt
      have : t ≠ h.target := by simpa [writes, k] using nt
      rw [setTable_other this]
      exact ⟨rfl, fun _ => rfl⟩
    | insert =>
      simp only [k] at se
      cases tt : d.tables h.target <;> cases ev : sem.eval q d <;> simp [tt, ev] at se
      obtain ⟨-, rfl⟩ := se
      intro _ u _
      by_cases ut : u = h.target
      · subst ut
        simp only [DB.setTable, if_true, cols?, tt, Option.map]
        exact ⟨trivial, fun n => absurd (by simp [writes, k]) n⟩
      · rw [setTable_other ut]
        exact ⟨rfl, fun _ => rfl⟩
  | other r =>
    rename_i s' o'
    cases o' <;> simp at ho
    obtain ⟨rfl, -⟩ := ho
    exact fo _ _ _ r

/-! The modeled Rust check. -/

/-- What a sound column check gives: equal columns, or with `names = false`
    (INSERT by position) equal column types. -/
def ColsMatch (names : Bool) (r s : Result V) : Prop :=
  if names then r.cols = s.cols else r.cols.map Col.type = s.cols.map Col.type

/-- The inner prover is sound under the facts it is given. -/
def ProveSound (sem : Sem V Q S) (fx : Facts ι V Q) (prove : List ι → Q → Q → Verdict) : Prop :=
  ∀ fs, SoundUnder sem (AllHold fx fs) (prove fs)

/-- `columns_agree` is sound under the facts it is given (identical queries,
    the same item over the same sources, the same base column, or, with the
    `types` feature, equal complete inferred types: the type checker is
    trusted). -/
def ColsSound (sem : Sem V Q S) (fx : Facts ι V Q) (cols : List ι → Bool → Q → Q → Bool) : Prop :=
  ∀ fs names a b, cols fs names a b = true → ∀ d, AllHold fx fs d → ∀ r s,
    sem.eval a d = some r → sem.eval b d = some s → ColsMatch names r s

/-- Query statements' results carry equal columns when the inner proof
    succeeds: the query path's own obligation (X-06), not this composition's. -/
def QueryCols (sem : Sem V Q S) (fx : Facts ι V Q) (prove : List ι → Q → Q → Verdict) : Prop :=
  ∀ fs a b, (prove fs a b).ok = true → ∀ d, AllHold fx fs d → ∀ r s,
    sem.eval a d = some r → sem.eval b d = some s → r.cols = s.cols

/-- `statement_nondeterminism`: when the gate admits a statement under the
    facts it was given (its tie analysis reads unique keys) with recorded
    assumptions that hold, the statement's outcomes from a state that meets
    those facts depend only on the observable state. -/
def GateSound (sem : Sem V Q S) (fx : Facts ι V Q) (gate : List ι → S → Option (List String))
    (holds : String → Prop) : Prop :=
  ∀ fs s xs, gate fs s = some xs → (∀ x ∈ xs, holds x) →
    ∀ d e o o', AllHold fx fs d → DBEquiv sem d e → sem.run s d o → sem.run s e o' →
      OptRel (DBEquiv sem) o o'

section
variable [DecidableEq H] [DecidableEq Q] [DecidableEq S]

def checked (prove : List ι → Q → Q → Verdict) (cols : List ι → Bool → Q → Q → Bool)
    (fs : List ι) (names : Bool) (a b : Q) : Verdict :=
  match prove fs a b with
  | .proven xs => if cols fs names a b then .proven xs else .unknown "the written columns are not shown to agree"
  | .unknown w => .unknown w

def gated (gate : List ι → S → Option (List String)) (fs : List ι) (s : S) : Verdict :=
  match gate fs s with
  | some xs => .proven xs
  | none => .unknown "the statements are identical, but their effect was not shown to be deterministic"

/-- `statement_pair` with the checks. `fs` are the facts the script still
    allows at this statement. -/
def pairC (prove : List ι → Q → Q → Verdict) (cols : List ι → Bool → Q → Q → Bool)
    (gate : List ι → S → Option (List String)) (fs : List ι) : Stmt H Q S → Stmt H Q S → Verdict
  | .query a, .query b => prove fs a b
  | .shell h a, .shell k b =>
    if h = k then
      if h.kind = .createView then checked prove cols [] true a b
      else checked prove cols fs (decide (h.kind ≠ .insert)) a b
    else .unknown "the statements write different objects, or the same object with different options"
  | .other s, .other t =>
    if s = t then gated gate fs s else .unknown "the statements differ and are not queries the prover reads"
  | _, _ => .unknown "the statements differ and are not queries the prover reads"

omit [DecidableEq H] [DecidableEq Q] [DecidableEq S] in
theorem checked_ok {prove : List ι → Q → Q → Verdict} {cols : List ι → Bool → Q → Q → Bool}
    {fs names a b xs} (ok : checked prove cols fs names a b = .proven xs) :
    prove fs a b = .proven xs ∧ cols fs names a b = true := by
  unfold checked at ok
  split at ok
  · rename_i ys p
    split at ok
    · cases ok; exact ⟨p, by assumption⟩
    · cases ok
  · cases ok

end

/-! Soundness of the corrected pair. -/

/-- What an INSERT by position needs: equal column types and equal rows. -/
def TyRows (r s : Result V) : Prop := r.cols.map Col.type = s.cols.map Col.type ∧ r.rows.Perm s.rows

section
variable {sem : Sem V Q S} {fx : Facts ι V Q}
variable {prove : List ι → Q → Q → Verdict} {cols : List ι → Bool → Q → Q → Bool}

theorem allHold_nil (d : DB V Q) : AllHold fx [] d := fun _ m => by cases m

/-- VP-05.O1: a view pair the corrected check proves stores definitions that
    agree on every database. -/
theorem view_equiv (psound : ProveSound sem fx prove) (csound : ColsSound sem fx cols)
    {a b : Q} (p : (prove [] a b).ok = true) (c : cols [] true a b = true) : QEquiv sem a b := by
  intro d
  have rows := psound [] a b p d (allHold_nil d)
  have cs := csound [] true a b c d (allHold_nil d)
  revert rows cs
  cases sem.eval a d <;> cases sem.eval b d <;> simp [OptRel, ColsMatch]
  exact fun r cs => ⟨cs, r⟩

theorem combineTy {x y z : Option (Result V)} (p : OptRel RowsEq x y)
    (c : ∀ r s, x = some r → y = some s → r.cols.map Col.type = s.cols.map Col.type)
    (q : OptRel ResEq y z) : OptRel TyRows x z := by
  cases x <;> cases y <;> cases z <;> simp [OptRel] at p q ⊢
  rename_i r s t
  refine ⟨?_, p.trans q.2⟩
  rw [c r s rfl rfl, q.1]

/-- The shells' effects, from what each kind needs of the two queries. -/
theorem shellC_sound (h : Shell H) {a b : Q} {d e : DB V Q}
    (view : h.kind = .createView → QEquiv sem a b)
    (tbl : h.kind = .createTable → OptRel ResEq (sem.eval a d) (sem.eval b e))
    (ins : h.kind = .insert → OptRel TyRows (sem.eval a d) (sem.eval b e))
    (de : DBEquiv sem d e) :
    OptRel (DBEquiv sem) (shellEffect sem h a d) (shellEffect sem h b e) := by
  unfold shellEffect
  cases k : h.kind with
  | createView => exact setView_equiv de _ (view k)
  | createTable =>
    have ie := tbl k
    revert ie
    cases sem.eval a d <;> cases sem.eval b e <;> simp [OptRel]
    exact setTable_equiv de _
  | insert =>
    have ie := ins k
    have te := de.1 h.target
    revert ie te
    cases sem.eval a d <;> cases sem.eval b e <;> cases d.tables h.target <;>
      cases e.tables h.target <;> simp [OptRel]
    rename_i r s t u
    intro rs tu
    rw [rs.1, tu.1]
    by_cases c : u.cols.map Col.type = s.cols.map Col.type
    · simp only [c, if_true]
      exact setTable_equiv de _ ⟨rfl, tu.2.append rs.2⟩
    · simp only [c, if_false]

variable [DecidableEq H] [DecidableEq S]
variable {gate : List ι → S → Option (List String)} {holds : String → Prop}

/-- VP-05 and VP-06: one pair the corrected check proves, with its recorded
    assumptions holding, steps equivalent states to equivalent states with
    equivalent results, on a state that meets the facts it was given. -/
theorem pairC_sound (cong : Congruent sem) (qcols : QueryCols sem fx prove)
    (psound : ProveSound sem fx prove) (csound : ColsSound sem fx cols)
    (gsound : GateSound sem fx gate holds) {fs : List ι} {l r : Stmt H Q S} {xs : List String}
    (ok : pairC prove cols gate fs l r = .proven xs) (hx : ∀ x ∈ xs, holds x)
    {d e : DB V Q} (fd : AllHold fx fs d) (de : DBEquiv sem d e)
    {o o' : Outcome V Q} (x : Step sem l d o) (y : Step sem r e o') : OutEq sem o o' := by
  cases x with
  | query a d =>
    cases y with
    | query b e =>
      simp only [pairC] at ok
      have p : (prove fs a b).ok = true := by simp [ok, Verdict.ok]
      have ie : OptRel ResEq (sem.eval a d) (sem.eval b e) :=
        combine (psound fs a b p d fd) (qcols fs a b p d fd) (cong b d e de)
      revert ie
      cases sem.eval a d <;> cases sem.eval b e <;> simp [OptRel, OutEq]
      exact fun rs => ⟨de, rs⟩
    | shell => simp [pairC] at ok
    | other => simp [pairC] at ok
  | shell h a d =>
    cases y with
    | shell k b e =>
      simp only [pairC] at ok
      by_cases hk : h = k
      · subst hk
        rw [if_pos rfl] at ok
        have se : OptRel (DBEquiv sem) (shellEffect sem h a d) (shellEffect sem h b e) := by
          by_cases v : h.kind = .createView
          · rw [if_pos v] at ok
            obtain ⟨p, c⟩ := checked_ok ok
            have qe := view_equiv psound csound (by simp [p, Verdict.ok]) c
            exact shellC_sound h (fun _ => qe) (fun t => by rw [v] at t; cases t)
              (fun t => by rw [v] at t; cases t) de
          · rw [if_neg v] at ok
            obtain ⟨p, c⟩ := checked_ok ok
            have p' : (prove fs a b).ok = true := by simp [p, Verdict.ok]
            refine shellC_sound h (fun t => absurd t v) (fun t => ?_) (fun t => ?_) de
            · have c' : cols fs true a b = true := by simpa [t] using c
              exact combine (psound fs a b p' d fd)
                (fun r s hr hs => by
                  simpa [ColsMatch] using csound fs true a b c' d fd r s hr hs)
                (cong b d e de)
            · have c' : cols fs false a b = true := by simpa [t] using c
              exact combineTy (psound fs a b p' d fd)
                (fun r s hr hs => by
                  simpa [ColsMatch] using csound fs false a b c' d fd r s hr hs)
                (cong b d e de)
        revert se
        cases shellEffect sem h a d <;> cases shellEffect sem h b e <;> simp [OptRel, OutEq]
      · rw [if_neg hk] at ok
        cases ok
    | query => simp [pairC] at ok
    | other => simp [pairC] at ok
  | other xr =>
    cases y with
    | other yr =>
      rename_i s o1 t o2
      simp only [pairC] at ok
      by_cases st : s = t
      · subst st
        rw [if_pos rfl] at ok
        unfold gated at ok
        split at ok
        · rename_i ys g
          cases ok
          have := gsound fs s xs g hx _ _ _ _ fd de xr yr
          revert this
          cases o1 <;> cases o2 <;> simp [OptRel, OutEq]
        · cases ok
      · rw [if_neg st] at ok
        cases ok
    | query => simp [pairC] at ok
    | shell => simp [pairC] at ok

end

/-! The corrected script check. -/

section
variable [DecidableEq H] [DecidableEq Q] [DecidableEq S]

/-- `prove_statements` for two or more statements with the checks: pair `i`
    may use the facts `restrict w`, where `w` is what the earlier statements of
    both scripts may write. -/
def pairsC (prove : List ι → Q → Q → Verdict) (cols : List ι → Bool → Q → Q → Bool)
    (gate : List ι → S → Option (List String)) (wr : S → WSet) (restrict : WSet → List ι) :
    WSet → List (Stmt H Q S) → List (Stmt H Q S) → List String → Verdict
  | w, a :: as, b :: bs, acc =>
    match pairC prove cols gate (restrict w) a b with
    | .proven xs =>
      pairsC prove cols gate wr restrict ((w.union (writes wr a)).union (writes wr b)) as bs (acc ++ xs)
    | .unknown why => .unknown why
  | _, _, _, acc => .proven acc

def scriptC (prove : List ι → Q → Q → Verdict) (cols : List ι → Bool → Q → Q → Bool)
    (gate : List ι → S → Option (List String)) (wr : S → WSet) (restrict : WSet → List ι)
    (ls rs : List (Stmt H Q S)) : Verdict :=
  if ls.length ≠ rs.length then .unknown "the scripts hold different numbers of statements"
  else if ls = [] then .unknown "no statements"
  else pairsC prove cols gate wr restrict {} ls rs []

/-- Rust's `restrict` keeps no fact the model drops: matching by base name and
    over-approximating writes only drops more. -/
def Restricts (fx : Facts ι V Q) (fs0 : List ι) (restrict : WSet → List ι) : Prop :=
  ∀ w, ∀ i ∈ restrict w, i ∈ keep fx w fs0

omit [DecidableEq Q] in
theorem pairsC_acc {prove : List ι → Q → Q → Verdict} {cols : List ι → Bool → Q → Q → Bool}
    {gate : List ι → S → Option (List String)} {wr : S → WSet} {restrict : WSet → List ι} :
    ∀ {ls rs : List (Stmt H Q S)} {w acc As},
      pairsC prove cols gate wr restrict w ls rs acc = .proven As → ∀ x ∈ acc, x ∈ As
  | [], _, _, _, _, ok => by simp only [pairsC] at ok; cases ok; exact fun _ m => m
  | _ :: _, [], _, _, _, ok => by simp only [pairsC] at ok; cases ok; exact fun _ m => m
  | l :: ls, r :: rs, w, acc, As, ok => by
    simp only [pairsC] at ok
    split at ok
    · exact fun x m => pairsC_acc ok x (List.mem_append_left _ m)
    · cases ok

omit [DecidableEq Q] in
theorem keep_empty (fx : Facts ι V Q) (fs : List ι) : keep fx {} fs = fs := by
  simp [keep, kept]

variable {sem : Sem V Q S} {fx : Facts ι V Q}
variable {prove : List ι → Q → Q → Verdict} {cols : List ι → Bool → Q → Q → Bool}
variable {gate : List ι → S → Option (List String)} {holds : String → Prop}
variable {wr : S → WSet} {restrict : WSet → List ι} {fs0 : List ι}

omit [DecidableEq H] [DecidableEq Q] [DecidableEq S] in
theorem keep_step (loc : Local fx) (fo : FrameOther sem wr) {w : WSet} {l r : Stmt H Q S}
    {d d' : DB V Q} {out : Option (Result V)} (x : Step sem l d (some (d', out)))
    (fd : AllHold fx (keep fx w fs0) d) :
    AllHold fx (keep fx ((w.union (writes wr l)).union (writes wr r)) fs0) d' := by
  intro i m
  simp only [keep, List.mem_filter] at m
  obtain ⟨m, k⟩ := m
  obtain ⟨k, -⟩ := kept_union k
  obtain ⟨kw, kl⟩ := kept_union k
  have h := fd i (by simp [keep, m, kw])
  exact kept_step loc (step_frame fo x d' out rfl) kl h

omit [DecidableEq Q] in
theorem pairsC_sound (cong : Congruent sem) (qcols : QueryCols sem fx prove)
    (psound : ProveSound sem fx prove) (csound : ColsSound sem fx cols)
    (gsound : GateSound sem fx gate holds) (loc : Local fx) (fo : FrameOther sem wr)
    (rst : Restricts fx fs0 restrict) :
    ∀ {ls rs : List (Stmt H Q S)} {w acc As},
      pairsC prove cols gate wr restrict w ls rs acc = .proven As → (∀ x ∈ As, holds x) →
      ls.length = rs.length →
      ∀ {d e o o'}, AllHold fx (keep fx w fs0) d → DBEquiv sem d e →
        Run sem ls d o → Run sem rs e o' → ScriptEq sem o o'
  | [], [], _, _, _, _, _, _, _, _, _, _, _, de, .nil _, .nil _ => ⟨de, trivial⟩
  | [], _ :: _, _, _, _, _, _, n, _, _, _, _, _, _, _, _ => by simp at n
  | _ :: _, [], _, _, _, _, _, n, _, _, _, _, _, _, _, _ => by simp at n
  | l :: ls, r :: rs, w, acc, As, ok, hA, n, d, e, o, o', fd, de, x, y => by
    simp only [pairsC] at ok
    split at ok
    · rename_i xs hp
      have hx : ∀ x ∈ xs, holds x := fun x m =>
        hA x (pairsC_acc ok x (List.mem_append_right _ m))
      have fr : AllHold fx (restrict w) d := fun i m => fd i (rst w i m)
      have step : ∀ {p q}, Step sem l d p → Step sem r e q → OutEq sem p q :=
        fun a b => pairC_sound cong qcols psound csound gsound hp hx fr de a b
      cases x with
      | error x =>
        cases y with
        | error y => trivial
        | cons y _ => exact (step x y).elim
      | cons x xs' =>
        cases y with
        | error y => exact (step x y).elim
        | cons y ys =>
          rename_i d' out o1 e' out' o2
          have h := step x y
          simp only [OutEq, OptRel] at h
          have rest := pairsC_sound cong qcols psound csound gsound loc fo rst ok hA
            (by simpa using n) (keep_step (r := r) loc fo x fd) h.1 xs' ys
          revert rest
          cases o1 <;> cases o2 <;> simp [ScriptEq, OptRel, AllRel]
          exact fun a b => ⟨a, h.2, b⟩
    · cases ok

/-- VP-07.O1 and O2: a script pair the corrected check proves, with every
    recorded assumption holding, runs from equivalent states that meet the
    declared facts to equivalent states with equivalent statement results. No
    premise asks the statements to preserve the facts or to be deterministic,
    and no view premise remains. -/
theorem scriptC_sound (cong : Congruent sem) (qcols : QueryCols sem fx prove)
    (psound : ProveSound sem fx prove) (csound : ColsSound sem fx cols)
    (gsound : GateSound sem fx gate holds) (loc : Local fx) (fo : FrameOther sem wr)
    (rst : Restricts fx fs0 restrict) {ls rs : List (Stmt H Q S)} {As : List String}
    (ok : scriptC prove cols gate wr restrict ls rs = .proven As) (hA : ∀ x ∈ As, holds x)
    {d e : DB V Q} (fd : AllHold fx fs0 d) (de : DBEquiv sem d e) {o o'}
    (x : Run sem ls d o) (y : Run sem rs e o') : ScriptEq sem o o' := by
  unfold scriptC at ok
  by_cases n : ls.length = rs.length
  · rw [if_neg (by simpa using n)] at ok
    by_cases z : ls = []
    · rw [if_pos z] at ok; cases ok
    · rw [if_neg z] at ok
      exact pairsC_sound cong qcols psound csound gsound loc fo rst ok hA n
        (by rw [keep_empty]; exact fd) de x y
  · rw [if_pos n] at ok; cases ok

omit [DecidableEq Q] [DecidableEq S] in
/-- Refusing more stays sound: a column check that accepts only pairs a sound
    check accepts is sound. Without the `types` feature of kumosql-prover,
    `columns_agree` drops the inferred-type rule and refuses a column whose
    type is unknown, so `pairC_sound` and `scriptC_sound` hold for it as for
    the full check. -/
theorem colsSound_mono {c c' : List ι → Bool → Q → Q → Bool} (h : ColsSound sem fx c)
    (le : ∀ fs names a b, c' fs names a b = true → c fs names a b = true) :
    ColsSound sem fx c' :=
  fun fs names a b k => h fs names a b (le fs names a b k)

omit [DecidableEq Q] [DecidableEq S] in
/-- The check that knows no column types and refuses every pair is sound. -/
theorem colsSound_refuse : ColsSound sem fx (fun _ _ _ _ => false) :=
  fun _ _ _ _ k => by simp at k

end

#print axioms step_frame
#print axioms colsSound_mono
#print axioms colsSound_refuse
#print axioms view_equiv
#print axioms pairC_sound
#print axioms pairsC_sound
#print axioms scriptC_sound

/-! Negative controls: the counterexamples of ScriptComposition are refused
by the corrected check, for every prover, gate and column check that meets the
premises of `scriptC_sound`. -/

/-- The unique key of `t`, a fact that reads `t`. -/
def keyFacts : Facts Unit Nat Bool := ⟨fun _ => ["t"], fun _ => false, fun _ => UniqueK⟩

/-- The opaque statement of `facts_invalidated` appends a row to `t`. -/
def appendsT : Unit → WSet := fun _ => { rows := ["t"] }

/-- A prover that removes the DISTINCT only when it may use the key. -/
def proveKey (fs : List Unit) (a b : Bool) : Verdict :=
  if a = b ∨ () ∈ fs then .proven [] else .unknown "the key is not available"

theorem proveKey_sound : ProveSound distinctSem keyFacts proveKey := by
  intro fs a b ok d f
  by_cases m : () ∈ fs
  · exact distinct_sound a b rfl d (f () m)
  · have : a = b := by
      by_cases ab : a = b
      · exact ab
      · simp [proveKey, ab, m, Verdict.ok] at ok
    subst this
    exact OptRel.refl (R := RowsEq) (fun r => List.Perm.refl r.rows) _

theorem keyFacts_local : Local keyFacts := by
  intro i d e agree h r hr
  have := (agree "t" (by simp [keyFacts])).2 rfl
  exact h r (this.trans hr)

theorem appendsT_frame : FrameOther distinctSem appendsT := by
  intro s d e run _ t nt
  simp only [distinctSem] at run
  cases ht : d.tables "t" with
  | none => simp [ht] at run
  | some r =>
    simp only [ht, Option.map, Option.some.injEq] at run
    subst run
    by_cases tt : t = "t"
    · subst tt
      simp [DB.setTable, cols?, ht, appendsT]
    · rw [setTable_other tt]
      exact ⟨rfl, fun _ => rfl⟩

/-- VP-07.O2: the scripts of `facts_invalidated`. The unchecked composition
    proves them with the key-using prover; the corrected check drops the key
    after the INSERT and refuses them. -/
theorem facts_refused :
    (script (proveKey [()]) [.other (), table true] [.other (), table false]).ok = true ∧
    (scriptC proveKey (fun _ _ _ _ => true) (fun _ _ => some []) appendsT (fun w => keep keyFacts w [()])
      [.other (), table true] [.other (), table false]).ok = false := by
  decide

/-- VP-05.O1: every sound prover refuses the DISTINCT pair without facts, so
    the corrected check refuses the views of `view_needs_universal`, whatever
    facts the script allows. -/
theorem view_refused (prove : List Unit → Bool → Bool → Verdict)
    (psound : ProveSound distinctSem keyFacts prove)
    (cols : List Unit → Bool → Bool → Bool → Bool) (gate : List Unit → Unit → Option (List String))
    (fs : List Unit) :
    (pairC (H := Unit) prove cols gate fs (.shell ⟨.createView, "v", ()⟩ true)
      (.shell ⟨.createView, "v", ()⟩ false)).ok = false := by
  have refuse : (prove [] true false).ok = false := by
    cases p : (prove [] true false).ok
    · rfl
    · have := psound [] true false p (start.setTable "t" ⟨[col], [[1], [1]]⟩) (allHold_nil _)
      simp [distinctSem, DB.setTable, dedup, OptRel, RowsEq] at this
  simp only [pairC, if_true]
  unfold checked
  cases h : prove [] true false with
  | proven xs => simp [h, Verdict.ok] at refuse
  | unknown w => rfl

def noFacts : Facts Empty Int Bool := ⟨Empty.elim, Empty.elim, Empty.elim⟩

/-- VP-05.O2: every sound column check refuses the queries of `types_matter`,
    with or without names, so the corrected check refuses the CREATE TABLE AS
    pair. -/
theorem types_refused (cols : List Empty → Bool → Bool → Bool → Bool)
    (csound : ColsSound typedSem noFacts cols) (names : Bool) : cols [] names true false = false := by
  cases c : cols [] names true false
  · rfl
  · have := csound [] names true false c ⟨fun _ => none, fun _ => none⟩ (allHold_nil _) _ _ rfl rfl
    cases names <;> simp [ColsMatch] at this

theorem types_pair_refused (prove : List Empty → Bool → Bool → Verdict)
    (cols : List Empty → Bool → Bool → Bool → Bool) (csound : ColsSound typedSem noFacts cols)
    (gate : List Empty → Unit → Option (List String)) :
    (pairC (H := Unit) prove cols gate [] (.shell ⟨.createTable, "out", ()⟩ true)
      (.shell ⟨.createTable, "out", ()⟩ false)).ok = false := by
  simp only [pairC, if_true]
  rw [if_neg (by decide)]
  unfold checked
  split
  · rw [types_refused cols csound]; rfl
  · rfl

/-- VP-06.O1: no sound gate admits the volatile statement of
    `volatile_identical` with assumptions that hold. -/
theorem volatile_refused (gate : List Empty → Unit → Option (List String)) (holds : String → Prop)
    (gsound : GateSound volatileSem (Facts.mk Empty.elim Empty.elim Empty.elim) gate holds)
    (xs : List String) (g : gate [] () = some xs) : ¬ ∀ x ∈ xs, holds x := by
  intro hx
  have := gsound [] () xs g hx start start _ _ (allHold_nil _) (DBEquiv.refl _ _) (Or.inl rfl)
    (Or.inr rfl)
  simp only [OptRel, DBEquiv] at this
  have := this.1 "t"
  simp [DB.setTable, ResEq] at this

#print axioms facts_refused
#print axioms view_refused
#print axioms types_refused
#print axioms types_pair_refused
#print axioms volatile_refused

end ScriptChecks
