import Binding
import Qualified

/- From parsed SQLX arguments to the quoted name substituted at a complete
   table factor. A missing field is distinct from a non-string value. -/
namespace Resolution
open Qualified

inductive Field where
  | missing | lit (s : String) | other
  deriving DecidableEq

def Field.read : Field → Option (Option String)
  | .missing => some none
  | .lit s => some (some s)
  | .other => none

def Field.value : Field → Option String
  | .lit s => some s
  | _ => none

/-- Config uses or_else. A computed primary is recorded even when
    the alias supplies a string. A literal primary skips the alias. -/
def configField (primary alias : Field) : Field :=
  match primary.value with
  | some s => .lit s
  | none => if primary = .other then .other else alias

/-- RefCall.target checks both spellings, even if the first wins. -/
def objectField (primary alias : Field) : Option (Option String) := do
  let a ← primary.read
  let b ← alias.read
  return a.or b

theorem config_choice (a b : Field) :
    configField a b = if a = .missing then b else a := by cases a <;> rfl

theorem object_choice (a b : Field) :
    objectField a b = if b = .other then none else (configField a b).read := by
  cases a <;> cases b <;> rfl

inductive Extras where
  | absent | strings | nonString
  deriving DecidableEq

structure Fields where
  database : Field
  project : Field
  schema : Field
  dataset : Field
  name : Field
  extras : Extras

structure Target where
  db : Option String
  schema : Option String
  name : String
  deriving DecidableEq

def Fields.object (f : Fields) : Option Target := do
  let name ← f.name.value
  let db ← objectField f.database f.project
  let schema ← objectField f.schema f.dataset
  return ⟨db, schema, name⟩

def Fields.config (f : Fields) : Option Target := do
  let name ← f.name.value
  let db ← (configField f.database f.project).read
  let schema ← (configField f.schema f.dataset).read
  return ⟨db, schema, name⟩

theorem object_config (f : Fields) :
    f.object = if f.project = .other ∨ f.dataset = .other then none else f.config := by
  unfold Fields.object Fields.config
  rw [object_choice, object_choice]
  by_cases hp : f.project = .other <;> by_cases hd : f.dataset = .other <;>
    simp [hp, hd, Option.bind_eq_bind] <;> cases f.name.value <;> simp [bind, Option.bind]

theorem object_iff (f : Fields) :
    f.object.isSome = true ↔ f.name.value.isSome = true ∧
      f.database ≠ .other ∧ f.project ≠ .other ∧ f.schema ≠ .other ∧ f.dataset ≠ .other := by
  have ok (a b : Field) : (objectField a b).isSome = true ↔ a ≠ .other ∧ b ≠ .other := by
    cases a <;> cases b <;> simp [objectField, Field.read]
  rw [← @and_assoc (f.database ≠ .other) _ _, ← ok, ← ok]
  unfold Fields.object
  cases f.name.value <;> cases objectField f.database f.project <;>
    cases objectField f.schema f.dataset <;> simp

def positional : List Field → Option Target
  | [.lit n] => some ⟨none, none, n⟩
  | [.lit s, .lit n] => some ⟨none, some s, n⟩
  | [.lit d, .lit s, .lit n] => some ⟨some d, some s, n⟩
  | _ => none

theorem positional_iff (args : List Field) (t : Target) :
    positional args = some t ↔
      (args = [.lit t.name] ∧ t.db = none ∧ t.schema = none) ∨
      (∃ s, args = [.lit s, .lit t.name] ∧ t.db = none ∧ t.schema = some s) ∨
      (∃ d s, args = [.lit d, .lit s, .lit t.name] ∧ t.db = some d ∧ t.schema = some s) := by
  rcases t with ⟨db, schema, name⟩
  constructor
  · intro h
    unfold positional at h
    split at h <;> simp_all <;> grind
  · rintro (⟨rfl, rfl, rfl⟩ | ⟨s, rfl, rfl, rfl⟩ | ⟨d, s, rfl, rfl, rfl⟩) <;> rfl

/-- Ref and resolve share one dispatch. The self case represents a
    standalone zero-argument call, with absent or unreadable config as none. -/
inductive Request where
  | names (args : List Field)
  | object (fields : Fields)
  | selfRef (config : Option Fields)
  | when

def Request.target : Request → Option Target
  | .names xs => positional xs
  | .object f => f.object
  | _ => none

def Request.explicit : Request → Option Target
  | .selfRef cfg => cfg.bind Fields.config
  | .object f => if f.extras = .nonString then none else f.object
  | r => r.target

theorem explicit_object (f : Fields) :
    (Request.object f).explicit = some t ↔
      f.extras ≠ .nonString ∧ f.project ≠ .other ∧ f.dataset ≠ .other ∧ f.config = some t := by
  simp [Request.explicit, object_config]
  grind

def Target.render (t : Target) : Part :=
  join ((t.db.toList ++ t.schema.toList ++ [t.name]).map String.toList)

def Target.path (t : Target) : Option String :=
  if t.db.isSome && t.schema.isNone then none
  else if valid t.render then some (String.mk t.render) else none

theorem path_iff (t : Target) (p : String) :
    t.path = some p ↔ (t.db ≠ none → t.schema ≠ none) ∧
      valid t.render = true ∧ p.toList = t.render := by
  rcases t with ⟨_ | d, _ | s, n⟩ <;> cases p <;>
    simp [Target.path] <;> grind

def Request.path (r : Request) := r.explicit.bind Target.path

theorem resolved_iff (r : Request) (p : String) :
    r.path = some p ↔ ∃ t, r.explicit = some t ∧
      (t.db ≠ none → t.schema ≠ none) ∧ p.toList = t.render ∧
      1 ≤ (split p.toList).length ∧ (split p.toList).length ≤ 3 ∧
      ∀ c ∈ split p.toList, c ≠ [] ∧ trim space c = c ∧ '`' ∉ c := by
  simp only [Request.path, Option.bind_eq_some_iff, path_iff, ← valid_iff]
  grind

theorem lookup_key (r : Request) (p : String) (lower : Part → Part)
    (accepted : r.path = some p) :
    normalize lower p.toList = lower p.toList := by
  obtain ⟨t, _, _, _, ok⟩ := (resolved_iff r p).mp accepted
  exact normalized _ _ ((valid_iff _).mpr ok)

/-- Compose resolution with the ordered token check in Binding.pair. -/
structure Input where
  token : Nat
  relation : Bool
  request : Request

def Input.call (i : Input) : Binding.Call :=
  ⟨i.token, if i.relation then i.request.path else none⟩

theorem paired (keys : List Nat) (inputs : List Input) (out : List (Nat × String))
    (success : Binding.pair keys (inputs.map Input.call) = some out) :
    out.map Prod.fst = keys ∧ ∀ k p, (k, p) ∈ out →
      ∃ i ∈ inputs, i.token = k ∧ i.relation = true ∧
        i.request.path = some p ∧ valid p.toList = true := by
  obtain ⟨eq, calls⟩ := (Binding.pair_exact _ _ _).mp success
  refine ⟨eq, ?_⟩
  intro k p mem
  have hit : Binding.Call.mk k (some p) ∈ inputs.map Input.call := by
    rw [← calls]
    exact List.mem_map.mpr ⟨(k,p), mem, rfl⟩
  obtain ⟨i, hi, e⟩ := List.mem_map.mp hit
  simp [Input.call] at e
  obtain ⟨_, _, _, _, v⟩ := (resolved_iff i.request p).mp e.2.2
  exact ⟨i, hi, e.1, e.2.1, e.2.2, (valid_iff _).mpr v⟩

/-- After standalone-call recognition. For ref and resolve, literalSyntax
    requires the strict parser to consume each argument in full. Simple
    argument text has no slash, backslash or backtick. -/
def strict (r : Request) (literalSyntax : Bool) : Bool :=
  match r with
  | .selfRef _ => true
  | .when => false
  | .names _ => literalSyntax && r.target.isSome
  | .object f => literalSyntax && f.extras == .absent && r.target.isSome

def relation (r : Request) (literalSyntax simple : Bool) : Bool :=
  strict r literalSyntax || (simple && match r with | .when => false | _ => true)

theorem strict_relation (r : Request) (lit simple : Bool) (h : strict r lit = true) :
    relation r lit simple = true := by simp [relation, h]

theorem strict_explicit (r : Request) (lit : Bool) (h : strict r lit = true)
    (external : ∀ cfg, r ≠ .selfRef cfg) :
    r.explicit = r.target ∧ r.target.isSome = true := by
  cases r with
  | selfRef cfg => exact absurd rfl (external cfg)
  | object f =>
    simp [strict] at h
    exact ⟨by simp [Request.explicit, h.1.2, Request.target], h.2⟩
  | names xs => simp [strict, Request.explicit] at h ⊢; exact h.2
  | when => contradiction

/-- Replay fixed synthetic tables. Their normalized keys are distinct and
    each table contains one row with its zero-based registration index. -/
inductive Outcome where
  | unsupported | absent | row (id : Nat)
  deriving DecidableEq

def key (s : String) := normalize (List.map Char.toLower) s.toList

def readTable (path : Option String) (names : List String) : Outcome :=
  match path with
  | none => .unsupported
  | some p =>
    let keys := names.map key
    match lookup (key p) keys with
    | .missing => .absent
    | .ambiguous => .unsupported
    | .found k => .row (keys.idxOf k)

structure Observation where
  strictRef : Bool
  relationRef : Bool
  raw : Option Target
  path : Option String
  result : Outcome
  deriving DecidableEq

def replay (r : Request) (literalSyntax simple : Bool) (names : List String) : Observation :=
  let accepts := relation r literalSyntax simple
  let path := if accepts then r.path else none
  ⟨strict r literalSyntax, accepts, r.target, path, readTable path names⟩

/-- On a simple SELECT from a single complete relation, distinguish an
    invalid call from a missing table and an ambiguous suffix lookup. -/
theorem unsupported_iff (r : Request) (lit simple : Bool) (names : List String)
    (nd : (names.map key).Nodup) :
    (replay r lit simple names).result = .unsupported ↔
      relation r lit simple = false ∨ r.path = none ∨
        ∃ p, r.path = some p ∧ key p ∉ names.map key ∧
          ∃ a ∈ names.map key, ∃ b ∈ names.map key,
            candidate (key p) a = true ∧ candidate (key p) b = true ∧ a ≠ b := by
  cases rel : relation r lit simple with
  | false => simp [replay, rel, readTable]
  | true =>
    cases path : r.path with
    | none => simp [replay, rel, path, readTable]
    | some p =>
      simp only [replay, rel, path, readTable, ← ambiguous_iff _ _ nd]
      cases h : lookup (key p) (names.map key) <;> simp [h]

theorem absent_iff (r : Request) (lit simple : Bool) (names : List String) :
    (replay r lit simple names).result = .absent ↔
      relation r lit simple = true ∧ ∃ p, r.path = some p ∧ key p ∉ names.map key ∧
        ∀ k ∈ names.map key, candidate (key p) k = false := by
  cases rel : relation r lit simple with
  | false => simp [replay, rel, readTable]
  | true =>
    cases path : r.path with
    | none => simp [replay, rel, path, readTable]
    | some p =>
      simp only [replay, rel, path, readTable, ← missing_iff]
      cases h : lookup (key p) (names.map key) <;> simp [h]

theorem exact_read (r : Request) (lit simple : Bool) (names : List String) (p : String)
    (rel : relation r lit simple = true) (path : r.path = some p)
    (registered : key p ∈ names.map key) :
    (replay r lit simple names).result = .row ((names.map key).idxOf (key p)) := by
  simp [replay, rel, path, readTable, exact_wins _ _ registered]

#print axioms unsupported_iff
#print axioms absent_iff
#print axioms exact_read
#print axioms strict_relation
#print axioms strict_explicit
#print axioms config_choice
#print axioms object_choice
#print axioms object_config
#print axioms object_iff
#print axioms positional_iff
#print axioms explicit_object
#print axioms path_iff
#print axioms resolved_iff
#print axioms lookup_key
#print axioms paired
end Resolution
