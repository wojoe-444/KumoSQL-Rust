/-!
Script-local routines and masked statements in `prove_statements`
(crates/kumosql-prover/src/equivalence.rs).

`script_routine_calls_match` folds names with ASCII upper case only to find
calls that may reach a function the scripts create. It then compares the exact
call spellings, statement by statement. Names are modeled as character lists,
and folding as `Char.toUpper`, which like Rust's `to_ascii_uppercase` changes
only `a` to `z`.

The second part models identical statements that hold masked SQLX
expressions: the sentinel numbers in the AST and the restored text.
-/
namespace ScriptRoutines

abbrev Name := List Char

def fold (n : Name) : Name := n.map Char.toUpper

/-- What the check reads from one statement: the dotted name of a
    `CREATE FUNCTION`, and the dotted names of the calls in walk order. -/
structure St where
  creates : Option Name
  calls : List Name

def created (l r : List St) : List Name :=
  (l ++ r).filterMap fun s => s.creates.map fold

/-- The calls that may reach a created function, with their exact spelling. -/
def localCalls (cs : List Name) (s : St) : List Name :=
  s.calls.filter fun n => fold n ∈ cs

/-- `script_routine_calls_match`. -/
def routinesMatch (l r : List St) : Bool :=
  let cs := created l r
  cs.isEmpty || (l.length == r.length && (l.zip r).all fun p => localCalls cs p.1 == localCalls cs p.2)

inductive Callee (B : Type)
  | script (body : B)
  | builtin (name : Name)

/-- Any resolution rule for calls, given the script's definitions, may be
    case-sensitive or not, provided a call reaches a script function only
    when its folded spelling matches a defined name. -/
def Local (resolve : List (Name × B) → Name → Callee B) : Prop :=
  ∀ defs n b, resolve defs n = .script b → fold n ∈ defs.map (fun d => fold d.1)

def scriptCallees (resolve : List (Name × B) → Name → Callee B) (defs : List (Name × B))
    (s : St) : List B :=
  s.calls.filterMap fun n =>
    match resolve defs n with
    | .script b => some b
    | .builtin _ => none

theorem callees_local {resolve : List (Name × B) → Name → Callee B} (loc : Local resolve)
    {defs : List (Name × B)} {cs : List Name} (sub : ∀ d ∈ defs, fold d.1 ∈ cs) (s : St) :
    scriptCallees resolve defs s =
      (localCalls cs s).filterMap fun n =>
        match resolve defs n with
        | .script b => some b
        | .builtin _ => none := by
  unfold scriptCallees localCalls
  generalize s.calls = ns
  induction ns with
  | nil => rfl
  | cons n ns ih =>
    by_cases m : fold n ∈ cs
    · cases h : resolve defs n <;> simp [m, h, ih]
    · have : ∀ b, resolve defs n ≠ .script b := by
        intro b e
        obtain ⟨d, dm, de⟩ := List.mem_map.mp (loc _ _ _ e)
        exact m (de ▸ sub d dm)
      cases h : resolve defs n with
      | script b => exact absurd h (this b)
      | builtin _ => simp [m, ih, h]

theorem filter_none (xs : List α) : xs.filter (fun _ => false) = [] := by
  induction xs <;> simp_all [List.filter]

/-- VP-07.O4: when the check passes and every definition the resolver uses
    is created in one of the scripts, each statement pair reaches the same
    script functions in the same order, whatever the case rule of the
    resolver. The definitions themselves are identical statements, so both
    scripts share `defs`. -/
theorem calls_consistent {resolve : List (Name × B) → Name → Callee B} (loc : Local resolve)
    {defs : List (Name × B)} {l r : List St} (sub : ∀ d ∈ defs, fold d.1 ∈ created l r)
    (ok : routinesMatch l r = true) :
    ∀ p ∈ l.zip r, scriptCallees resolve defs p.1 = scriptCallees resolve defs p.2 := by
  intro p mem
  rw [callees_local loc sub, callees_local loc sub]
  simp only [routinesMatch, Bool.or_eq_true, List.isEmpty_iff, Bool.and_eq_true, beq_iff_eq,
    List.all_eq_true] at ok
  rcases ok with empty | ⟨_, all⟩
  · simp [localCalls, empty, filter_none]
  · rw [all p mem]

/-- The check compares spellings, not folded names. -/
def st (c : Option Name) (calls : List Name) : St := ⟨c, calls⟩

def lower : Name := ['f']
def upperF : Name := ['F']

def leftScript : List St := [st (some lower) [], st (some upperF) [], st none [lower]]
def rightScript : List St := [st (some lower) [], st (some upperF) [], st none [upperF]]

/-- A case-sensitive resolver: exact spelling first. -/
def exact (defs : List (Name × Nat)) (n : Name) : Callee Nat :=
  match defs.find? (fun d => d.1 == n) with
  | some d => .script d.2
  | none => .builtin n

def foldedMatch (l r : List St) : Bool :=
  (l.zip r).all fun p => (localCalls (created l r) p.1).map fold == (localCalls (created l r) p.2).map fold

/-- VP-07.O4 negative control: comparing folded spellings would accept a
    changed call `f` to `F` that a case-sensitive resolver sends to a
    different function. The Rust check refuses it. -/
theorem folded_unsafe :
    foldedMatch leftScript rightScript = true ∧ routinesMatch leftScript rightScript = false ∧
    scriptCallees exact [(lower, 0), (upperF, 1)] (st none [lower]) ≠
      scriptCallees exact [(lower, 0), (upperF, 1)] (st none [upperF]) := by
  decide

#print axioms callees_local
#print axioms calls_consistent
#print axioms folded_unsafe

/-! Masked statements. A masked SQLX expression becomes a sentinel in the
statement text; the AST holds its number. `Input::pair` requires equal
reference maps (and, for dynamic files, equal whole sources). -/

inductive Piece
  | text (s : String)
  | hole (i : Nat)
deriving DecidableEq

def holes : List Piece → List Nat
  | [] => []
  | .text _ :: ps => holes ps
  | .hole i :: ps => i :: holes ps

def restore (names : Nat → String) : List Piece → String
  | [] => ""
  | .text s :: ps => s ++ restore names ps
  | .hole i :: ps => names i ++ restore names ps

theorem restore_agree {f g : Nat → String} :
    ∀ ps : List Piece, (∀ i ∈ holes ps, f i = g i) → restore f ps = restore g ps
  | [], _ => rfl
  | .text s :: ps, h => by simp [restore, restore_agree ps (by simpa [holes] using h)]
  | .hole i :: ps, h => by
    simp only [holes, List.mem_cons, forall_eq_or_imp] at h
    simp [restore, h.1, restore_agree ps h.2]

/-- VP-06.O2: equal masked statements whose reference maps agree on their
    sentinels restore to the same text, and one compile function in one
    context then gives the same SQL. -/
theorem masked_identical (compile : C → String → P) (ctx : C) {l r : List Piece}
    {f g : Nat → String} (same : l = r) (names : ∀ i ∈ holes l, f i = g i) :
    compile ctx (restore f l) = compile ctx (restore g r) := by
  subst same
  rw [restore_agree l names]

/-- VP-06.O2 negative control: the same restored text compiled in two
    contexts (for example `self()` in two different files) need not agree. -/
theorem masked_contexts :
    ∃ (compile : Bool → String → String) (l : List Piece) (f : Nat → String),
      compile true (restore f l) ≠ compile false (restore f l) :=
  ⟨fun c s => if c then s else s ++ "!", [.hole 0], fun _ => "x", by decide⟩

#print axioms restore_agree
#print axioms masked_identical
#print axioms masked_contexts

end ScriptRoutines
