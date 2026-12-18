import RustExternal

/-!
VP-09.O3 and VP-08.O2 over the generated projection of the external
backends' verdicts (--external, RustExternal.lean).

Z3: `prove_equivalent_z3` reads Z3's output with `read_verdicts` and decides.
`z3_verdict` shows that a Proven result, given that Z3's sat and unsat answers
are correct for the formula each check asks about (the solver) and that those
formulas mean what the encoding says (VP-09.O1), establishes on every row
combination in the domain the three facts the bag argument of VP-09.O2 needs.
The controls are stated over the same projection: the domain must be sat, the
contradiction unsat, no answer unknown, and a run that answers one word to
every check never proves.

SQLSolver: `run_sqlsolver` asks for three answers. `sqlsolver_verdict` shows
that a Proven result, given SQLSolver's contract (sound on input it reads, EQ
on two inputs it cannot read, reads the empty wrapper of a query exactly when
it reads the query), means it read both queries and found them equivalent.
-/
namespace RustExternal

/-! Reading Z3's output. -/

theorem readFrom_spec (lines : List String) : ∀ (cs : List Check) (p : Nat)
    (vs : List (Check × Verdict)), readFrom lines p cs = some vs →
    vs.map (·.1) = cs ∧ ∀ i c v, vs[i]? = some (c, v) →
      lines[p + 2 * i]? = some c.marker ∧ ∃ w, lines[p + 2 * i + 1]? = some w ∧ word w = some v := by
  intro cs
  induction cs with
  | nil =>
    intro p vs h
    simp only [readFrom, Option.some.injEq] at h
    subst h
    simp
  | cons c cs ih =>
    intro p vs h
    simp only [readFrom] at h
    split at h
    · cases h
    rename_i hm
    have hm : lines[p]? = some c.marker := by simpa using hm
    split at h
    · cases h
    rename_i v hw
    cases hl : lines[p + 1]? with
    | none => simp [hl, word] at hw
    | some w =>
      rw [hl, Option.getD_some] at hw
      cases hr : readFrom lines (p + 1 + 1) cs with
      | none => simp [hr] at h
      | some rest =>
        simp only [hr, Option.map_eq_map, Option.map_some, Option.some.injEq] at h
        subst h
        obtain ⟨fst, at_⟩ := ih (p + 1 + 1) rest hr
        refine ⟨by simp [fst], ?_⟩
        intro i c' v' hi
        cases i with
        | zero =>
          simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq] at hi
          obtain ⟨rfl, rfl⟩ := hi
          exact ⟨by simpa using hm, w, by simpa using hl, hw⟩
        | succ i =>
          simp only [List.getElem?_cons_succ] at hi
          obtain ⟨m, w', l', ww⟩ := at_ i c' v' hi
          refine ⟨?_, w', ?_, ww⟩
          · rw [show p + 2 * (i + 1) = p + 1 + 1 + 2 * i by omega]; exact m
          · rw [show p + 2 * (i + 1) + 1 = p + 1 + 1 + 2 * i + 1 by omega]; exact l'

theorem readVerdicts_spec {lines : List String} {cs : List Check} {vs : List (Check × Verdict)}
    (h : readVerdicts lines cs = some vs) :
    vs.map (·.1) = cs ∧ ∀ i c v, vs[i]? = some (c, v) →
      lines[2 * i]? = some c.marker ∧ ∃ w, lines[2 * i + 1]? = some w ∧ word w = some v := by
  unfold readVerdicts at h
  split at h
  · cases h
  split at h
  · cases h
  have := readFrom_spec lines cs 0 vs h
  simpa using this

theorem verdictOf_some {vs : List (Check × Verdict)} {c : Check} {v : Verdict}
    (h : verdictOf vs c = some v) : ∃ i : Nat, vs[i]? = some (c, v) := by
  unfold verdictOf at h
  cases f : vs.find? (·.1 == c) with
  | none => simp [f] at h
  | some e =>
    simp only [f, Option.map_some, Option.some.injEq] at h
    have key := List.find?_some f
    have mem : e ∈ vs := List.mem_of_find?_eq_some f
    obtain ⟨i, hi, he⟩ := List.getElem_of_mem mem
    refine ⟨i, ?_⟩
    rw [List.getElem?_eq_getElem hi, he]
    obtain ⟨a, b⟩ := e
    simp only [beq_iff_eq] at key
    simp_all

theorem verdictOf_mem {vs : List (Check × Verdict)} {c : Check} (h : c ∈ vs.map (·.1)) :
    ∃ v, verdictOf vs c = some v := by
  unfold verdictOf
  cases f : vs.find? (·.1 == c) with
  | none =>
    rw [List.find?_eq_none] at f
    obtain ⟨e, m, rfl⟩ := List.mem_map.mp h
    exact absurd (by simp) (f e m)
  | some e => exact ⟨e.2, rfl⟩

theorem word_unsat {w : String} (h : word w = some .unsat) : w = "unsat" := by
  unfold word at h
  split at h <;> simp_all

theorem word_sat {w : String} (h : word w = some .sat) : w = "sat" := by
  unfold word at h
  split at h <;> simp_all

theorem checks_lazy (hl hs : Bool) : Check.lazy ∈ checksFor hl hs ↔ hl = true := by
  cases hl <;> cases hs <;> decide

theorem checks_errors (hl hs : Bool) : Check.errors ∈ checksFor hl hs ↔ hs = true := by
  cases hl <;> cases hs <;> decide

/-- What the encoding says each check's formula means (VP-09.O1). `F c env`
    holds when the interpretation `env` of the script's constants satisfies the
    assertions in scope at the `(check-sat)` after the echo of `c`'s marker. -/
structure Encodes {Env : Type} (F : Check → Env → Prop) (Dom : Env → Prop)
    (lazyF errL errR agreeF : Env → Bool) (hasLazy hasStrict : Bool) : Prop where
  domain : ∀ env, F .domain env ↔ Dom env
  lazy : ∀ env, F .lazy env ↔ Dom env ∧ lazyF env = true
  errors : ∀ env, F .errors env ↔ Dom env ∧ errL env ≠ errR env
  rows : ∀ env, F .rows env ↔ Dom env ∧ errL env = false ∧ errR env = false ∧ agreeF env = false
  noLazy : hasLazy = false → ∀ env, lazyF env = false
  noStrict : hasStrict = false → ∀ env, errL env = false ∧ errR env = false

/-- What a check's answer word tells about its formula, through the output
    `read_verdicts` accepted. -/
theorem answered {Env : Type} {F : Check → Env → Prop} {hasLazy hasStrict : Bool}
    {lines : List String} {vs : List (Check × Verdict)}
    (solver : ∀ i c w, (checksFor hasLazy hasStrict)[i]? = some c → lines[2 * i]? = some c.marker →
      lines[2 * i + 1]? = some w →
      (w = "unsat" → ∀ env, ¬ F c env) ∧ (w = "sat" → ∃ env, F c env))
    (read : readVerdicts lines (checksFor hasLazy hasStrict) = some vs)
    {c : Check} {v : Verdict} (h : verdictOf vs c = some v) :
    (v = .unsat → ∀ env, ¬ F c env) ∧ (v = .sat → ∃ env, F c env) := by
  obtain ⟨fst, at_⟩ := readVerdicts_spec read
  obtain ⟨i, hi⟩ := verdictOf_some h
  obtain ⟨m, w, l, ww⟩ := at_ i c v hi
  have ci : (checksFor hasLazy hasStrict)[i]? = some c := by
    rw [← fst, List.getElem?_map, hi]; rfl
  have s := solver i c w ci m l
  constructor
  · intro u; subst u; exact s.1 (word_unsat ww)
  · intro u; subst u; exact s.2 (word_sat ww)

theorem unsat_of {vs : List (Check × Verdict)} {c : Check} {v : Verdict}
    (h : verdictOf vs c = some v) (known : vs.any (·.2 == .unknown) = false)
    (notSat : (verdictOf vs c == some .sat) = false) : v = .unsat := by
  obtain ⟨i, hi⟩ := verdictOf_some h
  have mem : (c, v) ∈ vs := List.mem_of_getElem? hi
  have : (v == .unknown) = false := by
    rw [List.any_eq_false] at known
    simpa using known _ mem
  rw [h] at notSat
  cases v <;> simp_all

/-- VP-09.O3: a Proven result of `prove_equivalent_z3`, with Z3's answers
    correct for the formulas the script asks about and those formulas meaning
    what the encoding says, reports `encoded.assumptions` and establishes, on
    every interpretation in the row domain, that no lazily evaluated arithmetic
    overflows, that the two queries overflow alike, and that when neither
    overflows they keep the same rows and produce the same output. -/
theorem z3_verdict {Env : Type} (F : Check → Env → Prop) (Dom : Env → Prop)
    (lazyF errL errR agreeF : Env → Bool) (hasLazy hasStrict : Bool)
    (assumptions lines out : List String)
    (solver : ∀ i c w, (checksFor hasLazy hasStrict)[i]? = some c → lines[2 * i]? = some c.marker →
      lines[2 * i + 1]? = some w →
      (w = "unsat" → ∀ env, ¬ F c env) ∧ (w = "sat" → ∃ env, F c env))
    (encoding : Encodes F Dom lazyF errL errR agreeF hasLazy hasStrict) :
    z3 hasLazy hasStrict assumptions lines = some out →
      (out = assumptions ∧ ∀ env, Dom env → lazyF env = false ∧ errL env = errR env ∧
        (errL env = false → errR env = false → agreeF env = true)) := by
  intro ok
  unfold z3 at ok
  cases read : readVerdicts lines (checksFor hasLazy hasStrict) with
  | none => simp [read] at ok
  | some vs =>
    simp only [read] at ok
    have fst := (readVerdicts_spec read).1
    unfold verdict at ok
    split at ok
    · cases ok
    split at ok
    · cases ok
    rename_i known
    have known : vs.any (·.2 == .unknown) = false := Bool.eq_false_iff.mpr known
    split at ok
    · cases ok
    rename_i lazyOk
    split at ok
    · cases ok
    rename_i errorsOk
    split at ok
    · rename_i rows
      cases ok
      refine ⟨rfl, fun env d => ⟨?_, ?_, ?_⟩⟩
      · cases hl : hasLazy
        · exact encoding.noLazy hl env
        · obtain ⟨v, hv⟩ := verdictOf_mem (c := .lazy) (by rw [fst]; exact (checks_lazy _ _).mpr hl)
          have u := unsat_of hv known (by simpa using lazyOk)
          have no := (answered solver read hv).1 u env
          cases f : lazyF env
          · rfl
          · exact absurd ((encoding.lazy env).mpr ⟨d, f⟩) no
      · cases hs : hasStrict
        · have := encoding.noStrict hs env
          rw [this.1, this.2]
        · obtain ⟨v, hv⟩ := verdictOf_mem (c := .errors)
            (by rw [fst]; exact (checks_errors _ _).mpr hs)
          have u := unsat_of hv known (by simpa using errorsOk)
          have no := (answered solver read hv).1 u env
          exact Classical.byContradiction fun ne => no ((encoding.errors env).mpr ⟨d, ne⟩)
      · intro el er
        have no := (answered solver read rows).1 rfl env
        cases f : agreeF env
        · exact absurd ((encoding.rows env).mpr ⟨d, el, er, f⟩) no
        · rfl
    · cases ok

/-- VP-09.O3 control: the row domain must be satisfiable. If no interpretation
    meets it (a broken encoding of the schema, under which every difference
    check would be vacuously unsat), no run with correct answers proves. -/
theorem vacuous_refused {Env : Type} {F : Check → Env → Prop} {Dom : Env → Prop}
    {lazyF errL errR agreeF : Env → Bool} {hasLazy hasStrict : Bool}
    {assumptions lines : List String}
    (solver : ∀ i c w, (checksFor hasLazy hasStrict)[i]? = some c → lines[2 * i]? = some c.marker →
      lines[2 * i + 1]? = some w →
      (w = "unsat" → ∀ env, ¬ F c env) ∧ (w = "sat" → ∃ env, F c env))
    (encoding : Encodes F Dom lazyF errL errR agreeF hasLazy hasStrict)
    (empty : ∀ env, ¬ Dom env) : z3 hasLazy hasStrict assumptions lines = none := by
  unfold z3
  cases read : readVerdicts lines (checksFor hasLazy hasStrict) with
  | none => rfl
  | some vs =>
    simp only
    unfold verdict
    cases d : verdictOf vs .domain with
    | none => simp
    | some v =>
      cases v with
      | sat =>
        obtain ⟨env, f⟩ := (answered solver read d).2 rfl
        exact absurd ((encoding.domain env).mp f) (empty env)
      | unsat => simp
      | unknown => simp

/-- VP-09.O3 control: a Proven result needs `sat` on the domain and `unsat`
    on the contradiction `kc > 3 ∧ kc < 2`, and no check answered unknown or
    timeout. -/
theorem controls_checked {hasLazy hasStrict : Bool} {assumptions lines out : List String}
    (ok : z3 hasLazy hasStrict assumptions lines = some out) :
    lines[0]? = some "kumo:domain" ∧ lines[1]? = some "sat" ∧
      lines[2]? = some "kumo:control" ∧ lines[3]? = some "unsat" ∧
      ∀ i w, i < (checksFor hasLazy hasStrict).length → lines[2 * i + 1]? = some w →
        word w ≠ some .unknown := by
  unfold z3 at ok
  cases read : readVerdicts lines (checksFor hasLazy hasStrict) with
  | none => simp [read] at ok
  | some vs =>
    simp only [read] at ok
    obtain ⟨fst, at_⟩ := readVerdicts_spec read
    unfold verdict at ok
    split at ok
    · cases ok
    rename_i controls
    split at ok
    · cases ok
    rename_i known
    have known : vs.any (·.2 == .unknown) = false := Bool.eq_false_iff.mpr known
    have noUnknown : ∀ i w, i < (checksFor hasLazy hasStrict).length → lines[2 * i + 1]? = some w →
        word w ≠ some .unknown := by
      intro i w hi hw
      have len : vs.length = (checksFor hasLazy hasStrict).length := by
        rw [← fst, List.length_map]
      have hv : i < vs.length := by omega
      have e : vs[i]? = some vs[i] := List.getElem?_eq_getElem hv
      obtain ⟨_, w', l', ww⟩ := at_ i vs[i].1 vs[i].2 (by rw [e])
      rw [hw] at l'
      cases l'
      rw [ww]
      intro u
      cases u' : vs[i].2 with
      | unknown =>
        rw [List.any_eq_false] at known
        have := known vs[i] (List.getElem_mem hv)
        simp [u'] at this
      | sat => rw [u'] at u; cases u
      | unsat => rw [u'] at u; cases u
    have shape : ∃ v0 v1 rest, vs = (.domain, v0) :: (.control, v1) :: rest := by
      have head : (checksFor hasLazy hasStrict).take 2 = [.domain, .control] := by
        cases hasLazy <;> cases hasStrict <;> rfl
      rw [← fst] at head
      match vs, head with
      | (a, v0) :: (b, v1) :: rest, h =>
        simp only [List.map_cons, List.take_succ_cons, List.take_zero, List.cons.injEq] at h
        obtain ⟨rfl, rfl, -⟩ := h
        exact ⟨v0, v1, rest, rfl⟩
    obtain ⟨dv, cv, rest, rfl⟩ := shape
    have hd : verdictOf ((.domain, dv) :: (.control, cv) :: rest) .domain = some dv := rfl
    have hc : verdictOf ((.domain, dv) :: (.control, cv) :: rest) .control = some cv := rfl
    have dsat : dv = .sat := by
      rw [hd, hc] at controls
      cases dv <;> cases cv <;> simp_all
    have cunsat : cv = .unsat := by
      rw [hd, hc] at controls
      cases dv <;> cases cv <;> simp_all
    subst dsat; subst cunsat
    have d0 := at_ 0 .domain .sat rfl
    have c1 := at_ 1 .control .unsat rfl
    obtain ⟨m0, w0, l0, ww0⟩ := d0
    obtain ⟨m1, w1, l1, ww1⟩ := c1
    refine ⟨by simpa [Check.marker] using m0, ?_, by simpa [Check.marker] using m1, ?_, ?_⟩
    · rw [show (1 : Nat) = 2 * 0 + 1 by rfl, l0, word_sat ww0]
    · rw [show (3 : Nat) = 2 * 1 + 1 by rfl, l1, word_unsat ww1]
    · exact noUnknown

/-- VP-09.O3 control: a Z3 that answers one word to every check never proves. -/
theorem constant_refused (hasLazy hasStrict : Bool) (a : Verdict) (assumptions : List String) :
    verdict assumptions ((checksFor hasLazy hasStrict).map (·, a)) = none := by
  cases a <;> cases hasLazy <;> cases hasStrict <;> rfl

#print axioms z3_verdict
#print axioms vacuous_refused
#print axioms controls_checked
#print axioms constant_refused

/-! SQLSolver. -/

/-- VP-08.O2: a Proven result of `run_sqlsolver` reports
    `SQLSOLVER_ASSUMPTIONS`, and, given SQLSolver's contract, it read both
    translated queries and found them equivalent. -/
theorem sqlsolver_verdict {Q : Type} (answer : Q → Q → String) (readable : Q → Prop)
    (equiv : Q → Q → Prop) (wrap : Q → Q)
    (sound : ∀ a b, readable a → readable b → answer a b = "EQ" → equiv a b)
    (fails : ∀ a b, ¬ readable a → ¬ readable b → answer a b = "EQ")
    (wrapped : ∀ q, readable (wrap q) ↔ readable q)
    (l r : Q) (assumptions verdicts out : List String) :
    verdicts = [answer l r, answer l (wrap l), answer r (wrap r)] →
    sqlsolver assumptions verdicts = some out →
      (out = assumptions ∧ readable l ∧ readable r ∧ equiv l r) := by
  intro run ok
  subst run
  simp only [sqlsolver] at ok
  split at ok
  · cases ok
  rename_i controls
  split at ok
  · rename_i main
    cases ok
    simp only [Bool.or_eq_true, beq_iff_eq, not_or] at controls
    have rl : readable l := Classical.byContradiction fun h =>
      controls.1 (fails _ _ h fun w => h ((wrapped l).mp w))
    have rr : readable r := Classical.byContradiction fun h =>
      controls.2 (fails _ _ h fun w => h ((wrapped r).mp w))
    exact ⟨rfl, rl, rr, sound l r rl rr (by simpa using main)⟩
  · cases ok

/-- VP-08.O2 negative control: a SQLSolver that reads nothing and answers EQ
    to every pair would report two different queries equivalent; the controls
    refuse it. -/
theorem sqlsolver_controls_needed (assumptions : List String) :
    sqlsolver assumptions ["EQ", "EQ", "EQ"] = none ∧
      sqlsolver assumptions ["EQ", "NEQ", "NEQ"] = some assumptions := by
  constructor <;> rfl

/-- VP-08.O2 control: an answer list of another length never proves. -/
theorem sqlsolver_three (assumptions verdicts out : List String)
    (ok : sqlsolver assumptions verdicts = some out) : verdicts.length = 3 := by
  unfold sqlsolver at ok
  split at ok
  · rfl
  · cases ok

#print axioms sqlsolver_verdict
#print axioms sqlsolver_controls_needed
#print axioms sqlsolver_three

end RustExternal
