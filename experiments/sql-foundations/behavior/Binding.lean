/- SQLX evaluator after section recognition. Only nontrivial SQL sections
   are bodies. Targets are resolved without evaluating JavaScript. -/
namespace Binding

inductive Section where
  | body | config | ignored
  deriving DecidableEq

def collect : Bool → Bool → List Section → Bool
  | _, body, [] => body
  | config, body, .ignored :: xs => collect config body xs
  | config, body, .config :: xs => !config && collect true body xs
  | config, body, .body :: xs => !body && collect config true xs

theorem collect_iff (xs : List Section) (config body : Bool) :
    collect config body xs = true ↔
      config.toNat + xs.count .config ≤ 1 ∧ body.toNat + xs.count .body = 1 := by
  induction xs generalizing config body with
  | nil => cases config <;> cases body <;> decide
  | cons x xs ih =>
    cases x <;> cases config <;> cases body <;>
      simp [collect, ih, show Section.config ≠ .body by decide,
        show Section.body ≠ .config by decide, show Section.ignored ≠ .body by decide,
        show Section.ignored ≠ .config by decide] <;> omega

/-- A call carries its matching token ID and the result of literal target
    resolution. Rejected or computed targets have no path. -/
structure Call where
  token : Nat
  path : Option String

def pair : List Nat → List Call → Option (List (Nat × String))
  | [], [] => some []
  | k :: ks, c :: cs => do
    if k != c.token then none else
      let path ← c.path
      let rest ← pair ks cs
      return (k, path) :: rest
  | _, _ => none

theorem pair_exact (keys : List Nat) (calls : List Call) (targets : List (Nat × String)) :
    pair keys calls = some targets ↔
      targets.map Prod.fst = keys ∧
      targets.map (fun t => Call.mk t.1 (some t.2)) = calls := by
  induction keys generalizing calls targets with
  | nil => cases calls <;> cases targets <;> simp [pair]
  | cons k ks ih =>
    cases calls with
    | nil => cases targets <;> simp [pair]
    | cons c cs =>
      rcases c with ⟨token, _ | path⟩
      · cases targets <;> simp [pair, Option.bind_eq_bind]
      · by_cases h : k = token
        · subst token
          cases targets <;> simp [pair, Option.bind_eq_some_iff, ih, and_assoc, and_left_comm, and_comm] <;> grind
        · cases targets <;> simp [pair, h] <;> grind

/-- Each complete, unquoted, non-CTE table factor consumes its key.
    Ineligible factors produce no event. -/
def pending (keys : List Nat) : List Nat → List Nat
  | [] => keys
  | k :: ks => pending (keys.erase k) ks

theorem pending_iff (keys eligible : List Nat) (unique : keys.Nodup) (k : Nat) :
    k ∈ pending keys eligible ↔ k ∈ keys ∧ k ∉ eligible := by
  induction eligible generalizing keys with
  | nil => simp [pending]
  | cons x xs ih =>
    rw [pending, ih _ (unique.erase x), List.Nodup.mem_erase_iff unique]
    simp [and_assoc, and_left_comm, and_comm]

theorem all_consumed (keys eligible : List Nat) (unique : keys.Nodup) :
    pending keys eligible = [] ↔ ∀ k ∈ keys, k ∈ eligible := by
  rw [List.eq_nil_iff_forall_not_mem]
  simp [pending_iff keys eligible unique]

inductive Preserves : List Bool → List Bool → Prop where
  | nil : Preserves [] []
  | cons {x y xs ys} : (x = true → y = true) → Preserves xs ys → Preserves (x :: xs) (y :: ys)

/-- Every pre-existing CTE read remains local. Under that premise the
    evaluator's count check excludes capture of *any* newly bound ref. -/
theorem no_capture (before after : List Bool)
    (preserved : Preserves before after)
    (same : before.count true = after.count true) : before = after := by
  have le : ∀ a b : List Bool,
      Preserves a b → a.count true ≤ b.count true := by
    intro a b h
    induction h with
    | nil => exact Nat.le_refl _
    | @cons x y xs ys h _ ih =>
      cases x <;> cases y <;> simp at * <;> omega
  induction preserved with
  | nil => rfl
  | @cons x y xs ys h tail ih =>
    have := le xs ys tail
    cases x <;> cases y <;> simp at * <;> grind

#print axioms collect_iff
#print axioms pair_exact
#print axioms all_consumed
#print axioms no_capture
end Binding
