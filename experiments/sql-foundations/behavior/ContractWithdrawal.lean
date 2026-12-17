/- Contract withdrawal in kumosql-contracts/src/withdrawal.rs.

   `compare_withdrawal` validates the request, builds two prover bridges
   (the contract set as given and with the selected label disabled) under
   one fixed policy, context, options and admission policy, proves each
   pair in both runs and classifies the difference with `effect`. The model
   keeps the prover, the bridge and the contract set abstract: `Env.bridge`
   maps a contract set to the facts written into the prover schema, and
   `Env.prove` maps those facts and a pair's SQL to a full result. Status,
   timeouts, premises and their exact-text attribution are read from that
   result. Everything the request fixes (policy, context, options, admission
   policy) is folded into these two functions, so both runs use them alike
   by construction. Name and size checks use abstract predicates for the
   byte and control-character tests. -/
namespace ContractWithdrawal

inductive Status where
  | proven | notEquivalent | unknown
  deriving DecidableEq

/-- How strong a verdict is: an admitted premise can only move a verdict up. -/
def rank : Status → Nat
  | .notEquivalent => 0
  | .unknown => 1
  | .proven => 2

/-- `RunSummary` without its admission reasons: no SQL, literal or premise. -/
structure Summary where
  status : Status
  timedOut : Bool
  unsupported : Bool
  cites : Option Bool
  permitted : Bool
  deriving DecidableEq

inductive Effect where
  | changed | unchanged | unsupported | excluded | inconclusive
  deriving DecidableEq

/-- The fixed sentences of `effect` and of an excluded pair. -/
inductive Detail where
  | noRead | timeout | otherFacts | same | uncited | untraced | cited | counterexample
  | weaker | excluded
  deriving DecidableEq

/-- `effect` in withdrawal.rs, branch for branch. -/
def effect (w wo : Summary) (other : Bool) : Effect × Detail :=
  if w.unsupported || wo.unsupported then (.unsupported, .noRead)
  else if w.timedOut || wo.timedOut then (.inconclusive, .timeout)
  else if other then (.inconclusive, .otherFacts)
  else if w.status = wo.status then (.unchanged, .same)
  else if w.status = .proven ∧ w.cites = some false then (.inconclusive, .uncited)
  else if w.status = .proven ∧ w.cites = none then (.changed, .untraced)
  else if w.status = .proven then (.changed, .cited)
  else if w.status = .unknown ∧ wo.status = .notEquivalent then (.changed, .counterexample)
  else (.inconclusive, .weaker)

/-- A pair is changed exactly when both runs read the input, neither timed
    out, no other fact moved, the verdicts differ and the change is a proof
    gained that does not fail to cite the rule, or a counterexample that
    exists only without it. -/
theorem changed_iff (w wo : Summary) (other : Bool) :
    (effect w wo other).1 = .changed ↔
      w.unsupported = false ∧ wo.unsupported = false ∧ w.timedOut = false ∧
      wo.timedOut = false ∧ other = false ∧ w.status ≠ wo.status ∧
      ((w.status = .proven ∧ w.cites ≠ some false) ∨
        (w.status = .unknown ∧ wo.status = .notEquivalent)) := by
  unfold effect
  cases w with | mk s t u c p => cases wo with | mk s' t' u' c' p' =>
  cases u <;> cases u' <;> cases t <;> cases t' <;> cases other <;> simp
  cases s <;> cases s' <;> cases c <;> simp
  all_goals (rename_i b; cases b <;> simp)

/-- A change always strengthens the verdict with the rule: adding a premise
    never loses a proof or creates a counterexample. -/
theorem changed_direction {w wo : Summary} {other : Bool}
    (h : (effect w wo other).1 = .changed) : rank wo.status < rank w.status := by
  obtain ⟨_, _, _, _, _, ne, dir⟩ := (changed_iff w wo other).mp h
  rcases dir with ⟨p, _⟩ | ⟨u, n⟩
  · rw [p] at ne ⊢
    cases hs : wo.status <;> simp_all [rank]
  · simp [u, n, rank]

/-- A gained proof is credited only when it does not provably omit the rule. -/
theorem changed_cites {w wo : Summary} {other : Bool}
    (h : (effect w wo other).1 = .changed) (proven : w.status = .proven) :
    w.cites = some true ∨ w.cites = none := by
  obtain ⟨_, _, _, _, _, _, dir⟩ := (changed_iff w wo other).mp h
  rcases dir with ⟨_, c⟩ | ⟨u, _⟩
  · cases hc : w.cites with
    | none => exact Or.inr rfl
    | some b => cases b <;> simp_all
  · rw [proven] at u; cases u

/-- Unchanged exactly when both runs conclude the same verdict. -/
theorem unchanged_iff (w wo : Summary) (other : Bool) :
    (effect w wo other).1 = .unchanged ↔
      w.unsupported = false ∧ wo.unsupported = false ∧ w.timedOut = false ∧
      wo.timedOut = false ∧ other = false ∧ w.status = wo.status := by
  unfold effect
  cases w with | mk s t u c p => cases wo with | mk s' t' u' c' p' =>
  cases u <;> cases u' <;> cases t <;> cases t' <;> cases other <;> simp
  cases s <;> cases s' <;> cases c <;> simp
  all_goals (rename_i b; cases b <;> simp)

/-! ### Attribution -/

/-- A fact written to the prover schema, with its premise text when traceable. -/
structure Applied where
  fact : Nat
  premise : Option String
  deriving DecidableEq

/-- `ApplyReport::sources_of`: the applied facts whose premise is exactly `p`. -/
def sources (applied : List Applied) (p : String) : List Applied :=
  applied.filter fun a => a.premise == some p

/-- `cites`: `none` when the rule is not applied or untraceable, else whether
    some listed premise traces to it. -/
def cites (premises : List String) (applied : List Applied) (fact : Nat) : Option Bool :=
  let mine := applied.filter fun a => a.fact == fact
  if mine.isEmpty || mine.any (fun a => a.premise.isNone) then none
  else some (premises.any fun p => (sources applied p).any fun a => a.fact == fact)

/-- A proof cites the rule exactly when one of its premises is, by exact text,
    the premise of an applied fact with the rule's id. -/
theorem cites_true (premises : List String) (applied : List Applied) (fact : Nat) :
    cites premises applied fact = some true ↔
      (∃ a ∈ applied, a.fact = fact) ∧ (∀ a ∈ applied, a.fact = fact → a.premise.isSome) ∧
      ∃ p ∈ premises, ∃ a ∈ applied, a.fact = fact ∧ a.premise = some p := by
  unfold cites sources
  by_cases h : ((applied.filter fun a => a.fact == fact).isEmpty ||
      (applied.filter fun a => a.fact == fact).any (fun a => a.premise.isNone)) = true
  · rw [if_pos h]
    simp only [reduceCtorEq, false_iff]
    rintro ⟨⟨a, ma, fa⟩, all, _⟩
    simp only [Bool.or_eq_true, List.isEmpty_iff, List.any_eq_true, List.mem_filter,
      beq_iff_eq, Option.isNone_iff_eq_none] at h
    rcases h with e | ⟨b, ⟨mb, fb⟩, nb⟩
    · exact (List.filter_eq_nil_iff.mp e) a ma (by simp [fa])
    · have := all b mb fb; simp [nb] at this
  · rw [if_neg h]
    simp only [Bool.or_eq_true, List.isEmpty_iff, List.any_eq_true, List.mem_filter,
      beq_iff_eq, Option.isNone_iff_eq_none, not_or, not_exists, not_and] at h
    obtain ⟨ne, all⟩ := h
    simp only [Option.some.injEq, List.any_eq_true, List.mem_filter, beq_iff_eq]
    constructor
    · rintro ⟨p, mp, a, ⟨ma, pa⟩, fa⟩
      obtain ⟨a', ma'⟩ := List.exists_mem_of_ne_nil _ ne
      obtain ⟨ma', fa'⟩ := List.mem_filter.mp ma'
      refine ⟨⟨a', ma', by simpa using fa'⟩, fun b mb fb => ?_, p, mp, a, ma, fa, pa⟩
      cases hb : b.premise with
      | none => exact absurd hb (all b ⟨mb, fb⟩)
      | some _ => rfl
    · rintro ⟨_, _, p, mp, a, ma, fa, pa⟩
      exact ⟨p, mp, a, ⟨ma, pa⟩, fa⟩

/-! ### The comparison -/

inductive Use where
  | applied | notAdmitted | notAuthorized | carried | unresolved
  deriving DecidableEq

/-- What one bridge produced: facts applied, carried and converted. -/
structure Bridge where
  applied : List Applied
  carried : List Nat
  converted : List Nat
  exploratory : Bool

/-- `rule_use`. -/
def ruleUse (b : Bridge) (fact : Nat) : Use :=
  if b.applied.any (fun a => a.fact == fact) then .applied
  else if b.carried.contains fact then .carried
  else if !b.converted.contains fact then .notAdmitted
  else if b.exploratory then .notAuthorized
  else .unresolved

/-- A full result. `sql` stands for every field that may carry the caller's
    SQL, literals or premise text. -/
structure Result (Q : Type) where
  summary : Status × Bool × Bool
  premises : List String
  permitted : Bool
  sql : Q

structure Pair (P : Type) where
  name : String
  query : P

/-- The environment shared by both runs. -/
structure Env (Set P Q : Type) where
  bridge : Set → Bridge
  disable : Set → String → Set
  factOf : Set → String → Option Nat
  prove : List Applied → P → Result Q
  goodName : String → Bool
  size : P → Nat

inductive Error where
  | unknownLabel (label : String)
  | noComparisons
  | tooMany (n : Nat)
  | badName (index : Nat)
  | duplicate (name : String)
  | tooLarge (name : String)
  deriving DecidableEq

def maxComparisons : Nat := 16
def maxQuery : Nat := 64 * 1024

/-- The pair checks of `validate`, in order, with the names seen so far. -/
def checkPairs {P : Type} (good : String → Bool) (size : P → Nat) :
    List String → Nat → List (Pair P) → Except Error Unit
  | _, _, [] => .ok ()
  | seen, n, p :: ps =>
    if !good p.name then .error (.badName n)
    else if seen.contains p.name then .error (.duplicate p.name)
    else if maxQuery < size p.query then .error (.tooLarge p.name)
    else checkPairs good size (p.name :: seen) (n + 1) ps

/-- `validate`: the selected fact id, or the first refusal. -/
def validate {Set P Q : Type} (env : Env Set P Q) (set : Set) (label : String)
    (pairs : List (Pair P)) : Except Error Nat :=
  match env.factOf set label with
  | none => .error (.unknownLabel label)
  | some fact =>
    if pairs.isEmpty then .error .noComparisons
    else if maxComparisons < pairs.length then .error (.tooMany pairs.length)
    else (checkPairs env.goodName env.size [] 0 pairs).map fun _ => fact

structure Outcome (Q : Type) where
  name : String
  effect : Effect
  detail : Detail
  with_ : Option Summary
  without : Option Summary
  results : Option (Result Q × Result Q)

structure Report (Q : Type) where
  label : String
  fact : Nat
  use : Use
  stillSupplied : Bool
  otherFacts : Bool
  comparisons : List (Outcome Q)

def summarize {Q : Type} (r : Result Q) (applied : List Applied) (fact : Nat) : Summary :=
  ⟨r.summary.1, r.summary.2.1, r.summary.2.2, cites r.premises applied fact, r.permitted⟩

/-- `compare_withdrawal`. -/
def compare {Set P Q : Type} (env : Env Set P Q) (set : Set) (label : String)
    (pairs : List (Pair P)) : Except Error (Report Q) :=
  (validate env set label pairs).map fun fact =>
    let w := env.bridge set
    let wo := env.bridge (env.disable set label)
    let use := ruleUse w fact
    let other := (w.applied.filter fun a => a.fact != fact) !=
      (wo.applied.filter fun a => a.fact != fact)
    { label, fact, use
      stillSupplied := wo.applied.any fun a => a.fact == fact
      otherFacts := other
      comparisons := pairs.map fun p =>
        if use != .applied then ⟨p.name, .excluded, .excluded, none, none, none⟩
        else
          let rw := env.prove w.applied p.query
          let rwo := env.prove wo.applied p.query
          let sw := summarize rw w.applied fact
          let swo := summarize rwo wo.applied fact
          let e := effect sw swo other
          ⟨p.name, e.1, e.2, some sw, some swo, some (rw, rwo)⟩ }

variable {Set P Q : Type}

/-- Refusal happens before any proof: there is a report exactly when
    validation passes. -/
theorem refused_iff (env : Env Set P Q) (set : Set) (label : String) (pairs : List (Pair P))
    (e : Error) :
    compare env set label pairs = .error e ↔ validate env set label pairs = .error e := by
  unfold compare
  cases validate env set label pairs <;> simp [Except.map]

/-- Validation errors depend on names, the label and query sizes only: two
    requests with the same names and sizes get the same answer whatever SQL
    they carry. -/
theorem validate_redacted (env : Env Set P Q) (set : Set) (label : String)
    (ps qs : List (Pair P))
    (names : ps.map Pair.name = qs.map Pair.name)
    (sizes : ps.map (fun p => env.size p.query) = qs.map (fun p => env.size p.query)) :
    validate env set label ps = validate env set label qs := by
  have len : ps.length = qs.length := by simpa using congrArg List.length names
  have pairs : ∀ seen n, checkPairs env.goodName env.size seen n ps =
      checkPairs env.goodName env.size seen n qs := by
    clear len
    induction ps generalizing qs with
    | nil => cases qs <;> simp_all
    | cons p ps ih =>
      cases qs with
      | nil => simp at names
      | cons q qs =>
        simp only [List.map_cons, List.cons.injEq] at names sizes
        intro seen n
        simp only [checkPairs, names.1, sizes.1, ih qs names.2 sizes.2]
  unfold validate
  cases env.factOf set label with
  | none => rfl
  | some fact =>
    have empty : ps.isEmpty = qs.isEmpty := by
      cases ps <;> cases qs <;> simp_all
    simp only [empty, len, pairs]

/-- One outcome per supplied pair, in the order given, under its own name. -/
theorem outcome_names (env : Env Set P Q) (set : Set) (label : String) (pairs : List (Pair P))
    (r : Report Q) (h : compare env set label pairs = .ok r) :
    r.comparisons.map Outcome.name = pairs.map Pair.name := by
  unfold compare at h
  cases hv : validate env set label pairs with
  | error e => simp [hv, Except.map] at h
  | ok fact =>
    simp only [hv, Except.map, Except.ok.injEq] at h
    subst h
    simp only [List.map_map]
    apply List.map_congr_left
    intro p _
    simp only [Function.comp]
    split <;> rfl

/-- The two runs differ only in the selected contract: when disabling it
    leaves the bridge unchanged, no pair is credited with a change. -/
theorem same_inputs (env : Env Set P Q) (set : Set) (label : String) (pairs : List (Pair P))
    (r : Report Q) (h : compare env set label pairs = .ok r)
    (same : env.bridge (env.disable set label) = env.bridge set) :
    ∀ o ∈ r.comparisons, o.effect ≠ .changed := by
  unfold compare at h
  cases hv : validate env set label pairs with
  | error e => simp [hv, Except.map] at h
  | ok fact =>
    simp only [hv, Except.map, Except.ok.injEq] at h
    subst h
    intro o mo
    simp only [List.mem_map] at mo
    obtain ⟨p, _, rfl⟩ := mo
    rw [same]
    split
    · simp
    · intro c
      have := changed_direction c
      simp at this

/-- An excluded pair is exactly one whose rule does not reach the prover; it
    carries no proof result. -/
theorem excluded_iff (env : Env Set P Q) (set : Set) (label : String) (pairs : List (Pair P))
    (r : Report Q) (h : compare env set label pairs = .ok r) :
    ∀ o ∈ r.comparisons, (o.effect = .excluded ↔ r.use ≠ .applied) ∧
      (o.effect = .excluded → o.results = none) := by
  unfold compare at h
  cases hv : validate env set label pairs with
  | error e => simp [hv, Except.map] at h
  | ok fact =>
    simp only [hv, Except.map, Except.ok.injEq] at h
    subst h
    intro o mo
    simp only [List.mem_map] at mo
    obtain ⟨p, _, rfl⟩ := mo
    split
    · rename_i u
      simp only [bne_iff_ne, ne_eq] at u
      simp [u]
    · rename_i u
      simp only [bne_iff_ne, ne_eq, Decidable.not_not] at u
      simp only [u, ne_eq, not_true_eq_false, iff_false]
      unfold effect
      repeat (first | split | simp)

/-- A changed pair had the rule applied, no timeout, no other fact moved,
    and a strictly stronger verdict with the rule. -/
theorem changed_sound (env : Env Set P Q) (set : Set) (label : String) (pairs : List (Pair P))
    (r : Report Q) (h : compare env set label pairs = .ok r) :
    ∀ o ∈ r.comparisons, o.effect = .changed →
      r.use = .applied ∧ r.otherFacts = false ∧ ∃ w wo, o.with_ = some w ∧
        o.without = some wo ∧ w.timedOut = false ∧ wo.timedOut = false ∧
        rank wo.status < rank w.status := by
  unfold compare at h
  cases hv : validate env set label pairs with
  | error e => simp [hv, Except.map] at h
  | ok fact =>
    simp only [hv, Except.map, Except.ok.injEq] at h
    subst h
    intro o mo c
    simp only [List.mem_map] at mo
    obtain ⟨p, _, rfl⟩ := mo
    cases hu : (ruleUse (env.bridge set) fact != Use.applied)
    · simp only [hu, Bool.false_eq_true, if_false] at c ⊢
      have u : ruleUse (env.bridge set) fact = .applied := by simpa using hu
      obtain ⟨_, _, t, t', o', _⟩ := (changed_iff _ _ _).mp c
      exact ⟨u, o', _, _, rfl, rfl, t, t', changed_direction c⟩
    · simp [hu] at c

/-! ### Redaction of report lines -/

/-- A line fragment: a quoted name or label, a fact id, or a fixed code. -/
inductive Frag where
  | quoted (s : String)
  | factId (n : Nat)
  | use (u : Use)
  | supplied
  | effect (e : Effect)
  | detail (d : Detail)
  | verdict (s : Status) (timedOut unsupported permitted : Bool)
  deriving DecidableEq

def runFrag (s : Summary) : Frag := .verdict s.status s.timedOut s.unsupported s.permitted

/-- `WithdrawalReport::lines`. -/
def lines (r : Report Q) : List (List Frag) :=
  [[.quoted r.label, .factId r.fact, .use r.use]] ++
  (if r.stillSupplied then [[.supplied]] else []) ++
  r.comparisons.map fun c =>
    [.quoted c.name, .effect c.effect, .detail c.detail] ++
      match c.with_, c.without with
      | some w, some wo => [runFrag w, runFrag wo]
      | _, _ => []

/-- Erase every SQL-bearing result. -/
def erase (r : Report Q) : Report Unit :=
  { r with comparisons := r.comparisons.map fun c =>
      { c with results := c.results.map fun (a, b) =>
          ({ a with sql := () }, { b with sql := () }) } }

/-- Report lines are a function of the erased report: no SQL, literal or
    premise text reaches them. -/
theorem lines_redacted (r : Report Q) : lines r = lines (erase r) := by
  simp [lines, erase, List.map_map, Function.comp]

/-- Two reports that differ only in full results print the same lines. -/
theorem lines_ignore_results (r s : Report Q) (h : erase r = erase s) : lines r = lines s := by
  rw [lines_redacted r, lines_redacted s, h]

#print axioms changed_iff
#print axioms cites_true
#print axioms same_inputs
#print axioms validate_redacted
#print axioms lines_redacted
end ContractWithdrawal
