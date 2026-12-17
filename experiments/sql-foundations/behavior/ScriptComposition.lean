/-!
Composition of statement verdicts in `prove_statements`
(crates/kumosql-prover/src/equivalence.rs).

`statement_pair` proves a pair of statements in three ways. Two queries go to
the inner query prover. Two statements that `header` reads (CREATE TABLE AS,
CREATE VIEW, INSERT ... SELECT) must have equal headers, and then their
queries go to the inner prover. Any other pair is proven only when the parsed
statements are equal. A script is proven when it has as many statements as the
other, is nonempty, and every pair in order is proven.

The model gives statements a state semantics over databases of tables (bags
of rows with typed output columns) and stored views. The inner prover is an
arbitrary function whose successes are sound for the rows of the two queries on
every database that meets the declared facts `F`. The theorems state what the
composition adds on top of that, and the counterexamples show which premises
the Rust composition does not check.
-/
namespace ScriptComposition

/-- Two optional values are related when both are absent (both a runtime
    error) or both are present and related. -/
def OptRel (R : α → β → Prop) : Option α → Option β → Prop
  | none, none => True
  | some a, some b => R a b
  | _, _ => False

theorem OptRel.trans {R : α → α → Prop} (t : ∀ a b c, R a b → R b c → R a c) :
    ∀ {x y z : Option α}, OptRel R x y → OptRel R y z → OptRel R x z
  | none, none, none, _, _ => trivial
  | some _, some _, some _, h, k => t _ _ _ h k
  | none, some _, _, h, _ => h.elim
  | some _, none, _, h, _ => h.elim
  | none, none, some _, _, k => k.elim
  | some _, some _, none, _, k => k.elim

theorem OptRel.refl {R : α → α → Prop} (r : ∀ a, R a a) : ∀ x : Option α, OptRel R x x
  | none => trivial
  | some a => r a

structure Col where
  name : String
  type : String
deriving DecidableEq

/-- A query result or a stored table: typed output columns and rows. -/
structure Result (V : Type) where
  cols : List Col
  rows : List (List V)

/-- Equal results: the same columns, names and types, and the same rows as a bag. -/
def ResEq (r s : Result V) : Prop := r.cols = s.cols ∧ r.rows.Perm s.rows

/-- What an inner query proof certifies: the same rows as a bag. The output
    types are not part of it (audit X-06). -/
def RowsEq (r s : Result V) : Prop := r.rows.Perm s.rows

theorem ResEq.refl (r : Result V) : ResEq r r := ⟨rfl, List.Perm.refl _⟩

theorem ResEq.trans {r s t : Result V} (a : ResEq r s) (b : ResEq s t) : ResEq r t :=
  ⟨a.1.trans b.1, a.2.trans b.2⟩

structure DB (V Q : Type) where
  tables : String → Option (Result V)
  views : String → Option Q

def DB.setTable (d : DB V Q) (t : String) (r : Result V) : DB V Q :=
  { d with tables := fun u => if u = t then some r else d.tables u }

def DB.setView (d : DB V Q) (t : String) (q : Q) : DB V Q :=
  { d with views := fun u => if u = t then some q else d.views u }

/-- Query evaluation (`none` is a runtime error) and the possible outcomes of
    statements the prover does not read. A relation, so that determinism is a
    premise and not a modeling artifact. -/
structure Sem (V Q S : Type) where
  eval : Q → DB V Q → Option (Result V)
  run : S → DB V Q → Option (DB V Q) → Prop

/-- Equivalent queries on every database. -/
def QEquiv (sem : Sem V Q S) (a b : Q) : Prop :=
  ∀ d, OptRel ResEq (sem.eval a d) (sem.eval b d)

/-- Observationally equivalent databases: tables equal as bags with equal
    columns, and stored views equivalent as queries. -/
def DBEquiv (sem : Sem V Q S) (d e : DB V Q) : Prop :=
  (∀ t, OptRel ResEq (d.tables t) (e.tables t)) ∧
  (∀ v, OptRel (QEquiv sem) (d.views v) (e.views v))

theorem QEquiv.trans {sem : Sem V Q S} {a b c : Q} (x : QEquiv sem a b) (y : QEquiv sem b c) :
    QEquiv sem a c := fun d =>
  OptRel.trans (R := ResEq) (fun _ _ _ h k => ResEq.trans h k) (x d) (y d)

theorem QEquiv.refl (sem : Sem V Q S) (a : Q) : QEquiv sem a a := fun _ =>
  OptRel.refl ResEq.refl _

theorem DBEquiv.refl (sem : Sem V Q S) (d : DB V Q) : DBEquiv sem d d :=
  ⟨fun _ => OptRel.refl ResEq.refl _, fun _ => OptRel.refl (QEquiv.refl sem) _⟩

/-- Bag semantics with transparent views: a query cannot tell equivalent
    databases apart. A premise on the query language, not checked by Rust. -/
def Congruent (sem : Sem V Q S) : Prop :=
  ∀ q d e, DBEquiv sem d e → OptRel ResEq (sem.eval q d) (sem.eval q e)

/-- Statements the prover does not read have outcomes that depend only on the
    observable state. With `d = e` this includes determinism. -/
def RunRespects (sem : Sem V Q S) : Prop :=
  ∀ s d e o o', DBEquiv sem d e → sem.run s d o → sem.run s e o' → OptRel (DBEquiv sem) o o'

inductive Kind
  | createTable
  | createView
  | insert
deriving DecidableEq

/-- The part of a statement `header` keeps when it replaces the query with
    `SELECT 1`: the statement kind, the written object and its options. -/
structure Shell (H : Type) where
  kind : Kind
  target : String
  options : H
deriving DecidableEq

inductive Stmt (H Q S : Type)
  | query (q : Q)
  | shell (h : Shell H) (q : Q)
  | other (s : S)
deriving DecidableEq

inductive Verdict
  | proven (assumptions : List String)
  | unknown (reason : String)

def Verdict.ok : Verdict → Bool
  | .proven _ => true
  | .unknown _ => false

section
variable {H Q S : Type} [DecidableEq H] [DecidableEq Q] [DecidableEq S]

/-- `statement_pair`. -/
def pair (prove : Q → Q → Verdict) : Stmt H Q S → Stmt H Q S → Verdict
  | .query a, .query b => prove a b
  | .shell h a, .shell k b =>
    if h = k then prove a b
    else .unknown "the statements write different objects, or the same object with different options"
  | l, r =>
    if l = r then .proven []
    else .unknown "the statements differ and are not queries the prover reads"

/-- The three ways a pair is proven. -/
theorem pair_ok (prove : Q → Q → Verdict) (l r : Stmt H Q S) :
    (pair prove l r).ok = true ↔
      (∃ a b, l = .query a ∧ r = .query b ∧ (prove a b).ok = true) ∨
      (∃ h a b, l = .shell h a ∧ r = .shell h b ∧ (prove a b).ok = true) ∨
      (∃ s, l = .other s ∧ r = .other s) := by
  cases l with
  | query a => cases r <;> simp [pair, Verdict.ok]
  | shell h a =>
    cases r with
    | shell k b =>
      by_cases e : h = k
      · subst e
        rw [show pair (S := S) prove (.shell h a) (.shell h b) = prove a b by simp [pair]]
        constructor
        · intro p; exact Or.inr (Or.inl ⟨h, a, b, rfl, rfl, p⟩)
        · rintro (⟨_, _, x, _, _⟩ | ⟨_, _, _, x, y, p⟩ | ⟨_, x, _⟩)
          · cases x
          · cases x; cases y; exact p
          · cases x
      · simp [pair, e, Verdict.ok]
        intro x
        exact absurd x.symm e
    | _ => simp [pair, Verdict.ok]
  | other s =>
    cases r with
    | other t =>
      by_cases e : s = t
      · subst e; simp [pair, Verdict.ok]
      · simp [pair, e, Verdict.ok]
        exact fun x => absurd x.symm e
    | _ => simp [pair, Verdict.ok]

/-- An identical pair the prover does not read is proven with no recorded
    assumption, whatever the statement does (VP-06: no volatility gate and no
    masked-expression assumption on this path). -/
theorem identical_records_nothing (prove : Q → Q → Verdict) (s : S) :
    pair (H := H) prove (.other s) (.other s) = .proven [] := by
  simp [pair]

end

def shellEffect (sem : Sem V Q S) (h : Shell H) (q : Q) (d : DB V Q) : Option (DB V Q) :=
  match h.kind with
  | .createView => some (d.setView h.target q)
  | .createTable => (sem.eval q d).map (d.setTable h.target)
  | .insert =>
    match d.tables h.target, sem.eval q d with
    | some t, some r =>
      -- INSERT by position: the result must fit the existing column types.
      if t.cols.map Col.type = r.cols.map Col.type then
        some (d.setTable h.target ⟨t.cols, t.rows ++ r.rows⟩)
      else none
    | _, _ => none

/-- A statement outcome: the next database and the statement's result, or a
    runtime error. -/
abbrev Outcome (V Q : Type) := Option (DB V Q × Option (Result V))

inductive Step (sem : Sem V Q S) : Stmt H Q S → DB V Q → Outcome V Q → Prop
  | query (q d) : Step sem (.query q) d ((sem.eval q d).map fun r => (d, some r))
  | shell (h q d) : Step sem (.shell h q) d ((shellEffect sem h q d).map fun e => (e, none))
  | other {s d o} : sem.run s d o → Step sem (.other s) d (o.map fun e => (e, none))

def OutEq (sem : Sem V Q S) : Outcome V Q → Outcome V Q → Prop :=
  OptRel fun x y => DBEquiv sem x.1 y.1 ∧ OptRel ResEq x.2 y.2

/-- Soundness of the inner query prover on databases that meet the declared
    facts `F` (the `ProveOptions` schema). Rows only. -/
def SoundUnder (sem : Sem V Q S) (F : DB V Q → Prop) (prove : Q → Q → Verdict) : Prop :=
  ∀ a b, (prove a b).ok = true → ∀ d, F d → OptRel RowsEq (sem.eval a d) (sem.eval b d)

/-- The output columns, including their types, agree whenever the inner proof
    succeeds. The composition needs this and the inner path does not certify it. -/
def ColsAgree (sem : Sem V Q S) (F : DB V Q → Prop) (prove : Q → Q → Verdict) : Prop :=
  ∀ a b, (prove a b).ok = true → ∀ d, F d → ∀ r s,
    sem.eval a d = some r → sem.eval b d = some s → r.cols = s.cols

/-- A stored view is read on later databases, which need not meet `F`. -/
def ViewPremise (sem : Sem V Q S) (l r : Stmt H Q S) : Prop :=
  ∀ h a b, l = .shell h a → r = .shell h b → h.kind = .createView → QEquiv sem a b

section
variable {V H Q S : Type}
variable {sem : Sem V Q S} {F : DB V Q → Prop} {prove : Q → Q → Verdict}

theorem combine {x y z : Option (Result V)} (p : OptRel RowsEq x y)
    (c : ∀ r s, x = some r → y = some s → r.cols = s.cols) (q : OptRel ResEq y z) :
    OptRel ResEq x z := by
  cases x <;> cases y <;> cases z <;> simp [OptRel] at p q ⊢
  exact ResEq.trans ⟨c _ _ rfl rfl, p⟩ q

theorem inner_eq (cong : Congruent sem) (sound : SoundUnder sem F prove)
    (cols : ColsAgree sem F prove) {a b : Q} (ok : (prove a b).ok = true)
    {d e : DB V Q} (fd : F d) (de : DBEquiv sem d e) :
    OptRel ResEq (sem.eval a d) (sem.eval b e) :=
  combine (sound a b ok d fd) (cols a b ok d fd) (cong b d e de)

theorem setTable_equiv {d e : DB V Q} (de : DBEquiv sem d e) (t : String)
    {r s : Result V} (rs : ResEq r s) : DBEquiv sem (d.setTable t r) (e.setTable t s) := by
  refine ⟨fun u => ?_, de.2⟩
  simp only [DB.setTable]
  split
  · exact rs
  · exact de.1 u

theorem setView_equiv {d e : DB V Q} (de : DBEquiv sem d e) (t : String)
    {a b : Q} (ab : QEquiv sem a b) : DBEquiv sem (d.setView t a) (e.setView t b) := by
  refine ⟨de.1, fun u => ?_⟩
  simp only [DB.setView]
  split
  · exact ab
  · exact de.2 u

/-- VP-05.O1 and O2: equal headers and a sound inner proof give equivalent
    effects (rows written to the same object with the same options, and an
    equivalent stored view) when the output columns also agree. -/
theorem shell_sound (cong : Congruent sem) (sound : SoundUnder sem F prove)
    (cols : ColsAgree sem F prove) (h : Shell H) {a b : Q}
    (ok : (prove a b).ok = true)
    (view : h.kind = .createView → QEquiv sem a b)
    {d e : DB V Q} (fd : F d) (de : DBEquiv sem d e) :
    OptRel (DBEquiv sem) (shellEffect sem h a d) (shellEffect sem h b e) := by
  have ie := inner_eq cong sound cols ok fd de
  unfold shellEffect
  cases k : h.kind with
  | createView => exact setView_equiv de _ (view k)
  | createTable =>
    revert ie
    cases sem.eval a d <;> cases sem.eval b e <;> simp [OptRel]
    exact setTable_equiv de _
  | insert =>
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

/-- VP-06.O1: identical unread statements have equivalent effects on
    equivalent states, provided their outcomes depend only on the observable
    state (in particular, they are deterministic). -/
theorem identical_sound (respects : RunRespects sem) {s : S} {d e : DB V Q}
    {o o' : Outcome V Q} (de : DBEquiv sem d e)
    (x : Step sem (.other (H := H) s) d o) (y : Step sem (.other (H := H) s) e o') :
    OutEq sem o o' := by
  cases x with
  | other x =>
    cases y with
    | other y =>
      have := respects _ _ _ _ _ de x y
      revert this
      rename_i p q
      cases p <;> cases q <;> simp [OptRel, OutEq]

variable [DecidableEq H] [DecidableEq Q] [DecidableEq S]

/-- One proven statement pair: equivalent states step to equivalent states with
    equivalent results. -/
theorem pair_sound (cong : Congruent sem) (respects : RunRespects sem)
    (sound : SoundUnder sem F prove) (cols : ColsAgree sem F prove)
    {l r : Stmt H Q S} (ok : (pair prove l r).ok = true) (view : ViewPremise sem l r)
    {d e : DB V Q} (fd : F d) (de : DBEquiv sem d e)
    {o o' : Outcome V Q} (x : Step sem l d o) (y : Step sem r e o') :
    OutEq sem o o' := by
  rcases (pair_ok prove l r).mp ok with ⟨a, b, rfl, rfl, p⟩ | ⟨h, a, b, rfl, rfl, p⟩ | ⟨s, rfl, rfl⟩
  · cases x; cases y
    have ie := inner_eq cong sound cols p fd de
    revert ie
    cases sem.eval a d <;> cases sem.eval b e <;> simp [OptRel, OutEq]
    exact fun rs => ⟨de, rs⟩
  · cases x; cases y
    have se := shell_sound cong sound cols h p (view h a b rfl rfl) fd de
    revert se
    cases shellEffect sem h a d <;> cases shellEffect sem h b e <;> simp [OptRel, OutEq]
  · exact identical_sound respects de x y

/-- `prove_statements` for two or more statements: lengths agree and every
    pair in order is proven. The assumptions are collected in order. -/
def pairs (prove : Q → Q → Verdict) : List (Stmt H Q S) → List (Stmt H Q S) → List String → Verdict
  | a :: as, b :: bs, acc =>
    match pair prove a b with
    | .proven xs => pairs prove as bs (acc ++ xs)
    | .unknown why => .unknown why
  | _, _, acc => .proven acc

def script (prove : Q → Q → Verdict) (ls rs : List (Stmt H Q S)) : Verdict :=
  if ls.length ≠ rs.length then .unknown "the scripts hold different numbers of statements"
  else if ls = [] then .unknown "no statements"
  else pairs prove ls rs []

/-- Pairwise relation on equal-length lists. -/
def AllRel (R : α → β → Prop) : List α → List β → Prop
  | [], [] => True
  | a :: as, b :: bs => R a b ∧ AllRel R as bs
  | _, _ => False

theorem AllRel.length_eq {R : α → β → Prop} :
    ∀ {as : List α} {bs : List β}, AllRel R as bs → as.length = bs.length
  | [], [], _ => rfl
  | _ :: _, _ :: _, h => by simp [AllRel.length_eq h.2]
  | [], _ :: _, h => h.elim
  | _ :: _, [], h => h.elim

theorem pairs_ok (prove : Q → Q → Verdict) :
    ∀ (ls rs : List (Stmt H Q S)) acc, ls.length = rs.length →
      ((pairs prove ls rs acc).ok = true ↔ AllRel (fun a b => (pair prove a b).ok = true) ls rs)
  | [], [], _, _ => by simp [pairs, AllRel, Verdict.ok]
  | a :: as, b :: bs, acc, n => by
    simp only [pairs, AllRel]
    cases pair prove a b with
    | proven xs => simpa [Verdict.ok] using pairs_ok prove as bs (acc ++ xs) (by simpa using n)
    | unknown w => simp [Verdict.ok]
  | [], _ :: _, _, n => by simp at n
  | _ :: _, [], _, n => by simp at n

/-- VP-07: the script verdict is proven exactly when the scripts are nonempty,
    have equal length and every pair in order is proven. -/
theorem script_ok (prove : Q → Q → Verdict) (ls rs : List (Stmt H Q S)) :
    (script prove ls rs).ok = true ↔
      ls ≠ [] ∧ AllRel (fun a b => (pair prove a b).ok = true) ls rs := by
  unfold script
  by_cases n : ls.length = rs.length
  · by_cases e : ls = []
    · subst e
      simp only [List.length_nil] at n
      simp [← n, Verdict.ok]
    · simp only [n, e, ne_eq, not_true_eq_false, if_false, not_false_eq_true, true_and]
      exact pairs_ok prove ls rs [] n
  · simp only [n, ne_eq, not_false_eq_true, if_true, Verdict.ok, Bool.false_eq_true, false_iff]
    exact fun ⟨_, all⟩ => n all.length_eq

/-- Sequential execution; a runtime error ends the script. -/
inductive Run (sem : Sem V Q S) :
    List (Stmt H Q S) → DB V Q → Option (DB V Q × List (Option (Result V))) → Prop
  | nil (d) : Run sem [] d (some (d, []))
  | error {s ss d} : Step sem s d none → Run sem (s :: ss) d none
  | cons {s ss d e out o} : Step sem s d (some (e, out)) → Run sem ss e o →
      Run sem (s :: ss) d (o.map fun x => (x.1, out :: x.2))

def ScriptEq (sem : Sem V Q S) :
    Option (DB V Q × List (Option (Result V))) → Option (DB V Q × List (Option (Result V))) → Prop :=
  OptRel fun x y => DBEquiv sem x.1 y.1 ∧ AllRel (OptRel ResEq) x.2 y.2

/-- Every statement of the left script keeps the declared facts. Rust does
    not check this (audit F-03). -/
def Preserves (sem : Sem V Q S) (F : DB V Q → Prop) (ls : List (Stmt H Q S)) : Prop :=
  ∀ s ∈ ls, ∀ d e out, F d → Step sem s d (some (e, out)) → F e

theorem allRel_ok (cong : Congruent sem) (respects : RunRespects sem)
    (sound : SoundUnder sem F prove) (cols : ColsAgree sem F prove) :
    ∀ {ls rs : List (Stmt H Q S)}, AllRel (fun a b => (pair prove a b).ok = true) ls rs →
      AllRel (ViewPremise sem) ls rs → Preserves sem F ls →
      ∀ {d e o o'}, F d → DBEquiv sem d e → Run sem ls d o → Run sem rs e o' → ScriptEq sem o o'
  | [], [], _, _, _, _, _, _, _, _, de, .nil _, .nil _ => ⟨de, trivial⟩
  | [], _ :: _, all, _, _, _, _, _, _, _, _, _, _ => all.elim
  | _ :: _, [], all, _, _, _, _, _, _, _, _, _, _ => all.elim
  | l :: ls, r :: rs, all, views, keep, d, e, o, o', fd, de, x, y => by
    have step : ∀ {p q}, Step sem l d p → Step sem r e q → OutEq sem p q :=
      fun a b => pair_sound cong respects sound cols all.1 views.1 fd de a b
    cases x with
    | error x =>
      cases y with
      | error y => trivial
      | cons y _ => exact (step x y).elim
    | cons x xs =>
      cases y with
      | error y => exact (step x y).elim
      | cons y ys =>
        rename_i d' out o1 e' out' o2
        have h := step x y
        simp only [OutEq, OptRel] at h
        have fd' := keep l (by simp) d d' out fd x
        have rest := allRel_ok cong respects sound cols all.2 views.2
          (fun s m => keep s (by simp [m])) fd' h.1 xs ys
        revert rest
        cases o1 <;> cases o2 <;> simp [ScriptEq, OptRel, AllRel]
        exact fun a b => ⟨a, h.2, b⟩

/-- VP-07.O1 and O2: a proven script runs from equivalent states to
    equivalent states with equivalent statement results, if every pair's inner
    proof is sound on the states the earlier statements produce. -/
theorem script_sound (cong : Congruent sem) (respects : RunRespects sem)
    (sound : SoundUnder sem F prove) (cols : ColsAgree sem F prove)
    {ls rs : List (Stmt H Q S)} (ok : (script prove ls rs).ok = true)
    (views : AllRel (ViewPremise sem) ls rs) (keep : Preserves sem F ls)
    {d e} (fd : F d) (de : DBEquiv sem d e) {o o'}
    (x : Run sem ls d o) (y : Run sem rs e o') : ScriptEq sem o o' :=
  allRel_ok cong respects sound cols ((script_ok prove ls rs).mp ok).2 views keep fd de x y

/-- A Dataform action: operations compiled from the non-SQL blocks around the
    statement the SQL block becomes. One compile function and context serve
    both files. -/
def action (compile : B → List S × Shell H × List S) (blocks : B) (q : Q) :
    List (Stmt H Q S) :=
  let (pre, h, post) := compile blocks
  pre.map .other ++ .shell h q :: post.map .other

theorem action_pairs (compile : B → List S × Shell H × List S) (blocks : B) {a b : Q}
    (ok : (prove a b).ok = true) :
    AllRel (fun l r => (pair prove l r).ok = true)
      (action compile blocks a) (action compile blocks b) := by
  unfold action
  obtain ⟨pre, h, post⟩ := compile blocks
  have others : ∀ xs : List S, AllRel (fun l r => (pair prove l r).ok = true)
      (xs.map (Stmt.other (H := H) (Q := Q))) (xs.map .other) := by
    intro xs; induction xs <;> simp_all [AllRel, pair, Verdict.ok]
  induction pre with
  | nil => simpa [AllRel, pair, ok] using others post
  | cons s pre ih => simpa [AllRel, pair, Verdict.ok] using ih

omit [DecidableEq H] [DecidableEq Q] [DecidableEq S] in
theorem views_around (pre post : List S) (h : Shell H) {a b : Q}
    (view : h.kind = .createView → QEquiv sem a b) :
    AllRel (ViewPremise sem) (pre.map .other ++ .shell h a :: post.map .other)
      (pre.map .other ++ .shell h b :: post.map .other) := by
  have others : ∀ xs : List S, AllRel (ViewPremise sem)
      (xs.map (Stmt.other (H := H) (Q := Q))) (xs.map .other) := by
    intro xs; induction xs <;> simp_all [AllRel, ViewPremise]
  induction pre with
  | nil =>
    refine ⟨?_, others post⟩
    intro h' a' b' l r k
    cases l; cases r
    exact view k
  | cons s pre ih => exact ⟨by simp [ViewPremise], ih⟩

/-- VP-07.O3: equal non-SQL blocks, compiled in one shared context, and an
    equivalent SQL body give equivalent compiled actions. -/
theorem action_sound (cong : Congruent sem) (respects : RunRespects sem)
    (sound : SoundUnder sem F prove) (cols : ColsAgree sem F prove)
    (compile : B → List S × Shell H × List S) (blocks : B) {a b : Q}
    (ok : (prove a b).ok = true) (view : (compile blocks).2.1.kind = .createView → QEquiv sem a b)
    (keep : Preserves sem F (action compile blocks a))
    {d e} (fd : F d) (de : DBEquiv sem d e) {o o'}
    (x : Run sem (action compile blocks a) d o) (y : Run sem (action compile blocks b) e o') :
    ScriptEq sem o o' := by
  refine allRel_ok cong respects sound cols (action_pairs compile blocks ok) ?_ keep fd de x y
  rcases hc : compile blocks with ⟨pre, h, post⟩
  rw [hc] at view
  simp only [action, hc]
  exact views_around pre post h view

end

#print axioms pair_ok
#print axioms identical_records_nothing
#print axioms shell_sound
#print axioms identical_sound
#print axioms pair_sound
#print axioms script_ok
#print axioms script_sound
#print axioms action_sound

/-! Negative controls. Each drops one premise of the theorems above and shows
that the Rust verdict is still proven while the conclusion fails. -/

def dedup [DecidableEq α] : List α → List α
  | [] => []
  | x :: xs => if x ∈ xs then dedup xs else x :: dedup xs

theorem dedup_nodup [DecidableEq α] : ∀ {l : List α}, l.Nodup → dedup l = l
  | [], _ => rfl
  | x :: xs, n => by
    simp only [List.nodup_cons] at n
    simp [dedup, n.1, dedup_nodup n.2]

def col : Col := ⟨"k", "INT64"⟩

/-- `true` is `SELECT DISTINCT k FROM t`, `false` is `SELECT k FROM t`. -/
def distinctSem : Sem Nat Bool Unit where
  eval q d := (d.tables "t").map fun r => ⟨[col], if q then dedup r.rows else r.rows⟩
  run _ d o := o = (d.tables "t").map fun r => d.setTable "t" ⟨r.cols, r.rows ++ [[1]]⟩

/-- The declared fact: `k` is a unique key of `t`. -/
def UniqueK (d : DB Nat Bool) : Prop := ∀ r, d.tables "t" = some r → r.rows.Nodup

def proveAll : Bool → Bool → Verdict := fun _ _ => .proven []

theorem distinct_sound : SoundUnder distinctSem UniqueK proveAll := by
  intro a b _ d f
  simp only [distinctSem]
  cases h : d.tables "t" with
  | none => trivial
  | some r =>
    have := dedup_nodup (f r h)
    cases a <;> cases b <;> simp [OptRel, RowsEq, this, List.Perm.refl]

def start : DB Nat Bool := ⟨fun u => if u = "t" then some ⟨[col], [[1]]⟩ else none, fun _ => none⟩

def table (q : Bool) : Stmt Unit Bool Unit := .shell ⟨.createTable, "out", ()⟩ q

theorem not_perm : ¬ List.Perm [[1]] [[1], [1]] := fun h => by
  have := h.length_eq
  simp at this

/-- VP-07.O2: an identical INSERT breaks the unique key that the next
    statement's proof uses. The script is proven, the inner proofs are sound
    under the declared facts and the start state meets them, but the two
    scripts write different bags. -/
theorem facts_invalidated :
    (script proveAll [.other (), table true] [.other (), table false]).ok = true ∧
    SoundUnder distinctSem UniqueK proveAll ∧ UniqueK start ∧
    ∃ o o', Run distinctSem [.other (), table true] start o ∧
      Run distinctSem [.other (), table false] start o' ∧ ¬ ScriptEq distinctSem o o' := by
  refine ⟨by decide, distinct_sound, ?_, ?_⟩
  · intro r h
    simp [start] at h
    subst h
    simp
  · let mid := start.setTable "t" ⟨[col], [[1], [1]]⟩
    have first : Step distinctSem (.other (H := Unit) ()) start ((some mid).map fun e => (e, none)) :=
      .other rfl
    have second : ∀ q, Step distinctSem (table q) mid
        ((shellEffect distinctSem ⟨.createTable, "out", ()⟩ q mid).map fun e => (e, none)) :=
      fun q => .shell _ _ _
    refine ⟨_, _, .cons first (.cons (second true) (.nil _)),
      .cons first (.cons (second false) (.nil _)), ?_⟩
    simp only [mid, DB.setTable, Option.map, ScriptEq, OptRel, DBEquiv, start]
    intro ⟨⟨tables, _⟩, _⟩
    have := tables "out"
    simp [ResEq, dedup] at this

/-- VP-05.O2: two queries with equal rows but different output types. The
    inner certificate holds for both, the headers are equal and the pair is
    proven, yet CREATE TABLE AS writes tables with different schemas. -/
def typedSem : Sem Int Bool Unit where
  eval q _ := some ⟨[⟨"x", if q then "INT64" else "NUMERIC"⟩], [[1]]⟩
  run _ _ _ := True

theorem types_matter :
    (pair (S := Unit) proveAll (.shell ⟨.createTable, "out", ()⟩ true)
      (.shell ⟨.createTable, "out", ()⟩ false)).ok = true ∧
    SoundUnder typedSem (fun _ => True) proveAll ∧
    ∀ d : DB Int Bool, ¬ OptRel (DBEquiv typedSem)
      (shellEffect typedSem ⟨Kind.createTable, "out", ()⟩ true d)
      (shellEffect typedSem ⟨Kind.createTable, "out", ()⟩ false d) := by
  refine ⟨by decide, fun _ _ _ _ _ => List.Perm.refl _, fun d => ?_⟩
  simp only [shellEffect, typedSem, Option.map, OptRel, DBEquiv]
  intro ⟨tables, _⟩
  have := tables "out"
  simp [DB.setTable, ResEq] at this

/-- VP-05.O1: a stored view is read on later databases. An inner proof that
    is sound only under the declared facts does not make the stored
    definitions equivalent. -/
theorem view_needs_universal :
    SoundUnder distinctSem UniqueK proveAll ∧
    ∀ d : DB Nat Bool, ¬ OptRel (DBEquiv distinctSem)
      (shellEffect distinctSem (⟨Kind.createView, "v", ()⟩ : Shell Unit) true d)
      (shellEffect distinctSem (⟨Kind.createView, "v", ()⟩ : Shell Unit) false d) := by
  refine ⟨distinct_sound, fun d => ?_⟩
  simp only [shellEffect, OptRel, DBEquiv, DB.setView]
  intro ⟨_, views⟩
  have q := views "v"
  simp only [if_true] at q
  have := q (start.setTable "t" ⟨[col], [[1], [1]]⟩)
  simp [distinctSem, DB.setTable, dedup] at this
  exact not_perm this.2

/-- VP-06.O1: a volatile statement (for example `UPDATE t SET x = RAND()`)
    has two possible outcomes. Identical statements are proven with no
    assumption, yet two runs from the same state can disagree. -/
def volatileSem : Sem Nat Bool Unit where
  eval _ _ := none
  run _ d o := o = some (d.setTable "t" ⟨[], [[0]]⟩) ∨ o = some (d.setTable "t" ⟨[], [[1]]⟩)

theorem volatile_identical :
    pair (H := Unit) proveAll (.other ()) (.other ()) = .proven [] ∧
    ∃ o o', Step volatileSem (.other (H := Unit) ()) start o ∧
      Step volatileSem (.other (H := Unit) ()) start o' ∧ ¬ OutEq volatileSem o o' := by
  refine ⟨rfl, _, _, .other (Or.inl rfl), .other (Or.inr rfl), ?_⟩
  simp only [Option.map, OutEq, OptRel, DBEquiv]
  intro ⟨⟨tables, _⟩, _⟩
  have := tables "t"
  simp [DB.setTable, ResEq] at this

#print axioms facts_invalidated
#print axioms types_matter
#print axioms view_needs_universal
#print axioms volatile_identical

end ScriptComposition
