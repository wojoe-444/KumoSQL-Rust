/- Token identities represent exact spellings. A statement marker is
   distinct from every literal token, including quoted text. -/
namespace ScriptSkeleton

abbrev Span := Nat × Nat
abbrev Token := Nat × Nat
abbrev Mark := Option Nat
abbrev Tagged := Option Nat × Nat

def covers (p : Nat) (r : Span) := r.1 ≤ p ∧ p < r.2

def locate (p : Nat) : List Span → Option Nat
  | [] => none
  | r :: rs => if r.1 ≤ p ∧ p < r.2 then some 0 else (locate p rs).map Nat.succ

theorem outside (p : Nat) (rs : List Span) :
    locate p rs = none ↔ ∀ r ∈ rs, ¬ covers p r := by
  induction rs with
  | nil => simp [locate]
  | cons r rs ih =>
    rw [locate,List.forall_mem_cons]
    split <;> simp_all [covers]

theorem first_match (p : Nat) (a b : List Span) (r : Span)
    (prior : ∀ s ∈ a, ¬ covers p s) (hit : covers p r) :
    locate p (a ++ r :: b) = some a.length := by
  induction a with
  | nil => simp [locate,show r.1 ≤ p ∧ p < r.2 from hit]
  | cons x xs ih =>
    rw [List.forall_mem_cons] at prior
    rw [List.cons_append,locate,if_neg (show ¬ (x.1 ≤ p ∧ p < x.2) from prior.1),ih prior.2]
    rfl

def tag (rs : List Span) (t : Token) : Tagged := (locate t.1 rs,t.2)

/-- One marker for each consecutive run of an interval index. The
    previous index resets when a non-rewriteable token is encountered. -/
def scan (prev : Option Nat) : List Tagged → List Mark
  | [] => []
  | (none,x) :: xs => some x :: scan none xs
  | (some i,_) :: xs =>
    if prev = some i then scan (some i) xs else none :: scan (some i) xs

def skeleton (rs : List Span) (ts : List Token) := scan none (ts.map (tag rs))

def keep : Tagged → Option Nat
  | (none,x) => some x
  | (some _,_) => none

theorem exact_tokens (ts : List Tagged) (prev : Option Nat) :
    (scan prev ts).filterMap id = ts.filterMap keep := by
  induction ts generalizing prev with
  | nil => rfl
  | cons t ts ih =>
    rcases t with ⟨_|i,x⟩ <;> simp [scan,keep,ih]
    split <;> simp [ih]

def retained (rs : List Span) (ts : List Token) :=
  ts.filterMap fun t => if locate t.1 rs = none then some t.2 else none

theorem retain (rs : List Span) (ts : List Token) :
    (skeleton rs ts).filterMap id = retained rs ts := by
  rw [skeleton,exact_tokens,List.filterMap_map]
  unfold retained
  congr 1
  funext t
  cases h : locate t.1 rs <;> simp [Function.comp,tag,keep,h]

theorem same_outside {rs ss : List Span} {ts us : List Token}
    (same : skeleton rs ts = skeleton ss us) : retained rs ts = retained ss us := by
  rw [← retain,← retain,same]

theorem append (xs ys : List Tagged) (prev : Option Nat) :
    scan prev (xs ++ ys) =
      scan prev xs ++ scan (xs.foldl (fun _ t => t.1) prev) ys := by
  induction xs generalizing prev with
  | nil => rfl
  | cons t xs ih =>
    rcases t with ⟨_|i,x⟩ <;> simp [scan,ih]
    split <;> rfl

def run (i : Nat) (xs : List Nat) : List Tagged := xs.map fun x => (some i,x)

theorem continued (i : Nat) (xs : List Nat) (tail : List Tagged) :
    scan (some i) (run i xs ++ tail) = scan (some i) tail := by
  induction xs with
  | nil => rfl
  | cons x xs ih => simpa [run,scan] using ih

theorem single_marker (i x : Nat) (xs : List Nat) (tail : List Tagged) (prev : Option Nat)
    (fresh : prev ≠ some i) :
    scan prev (run i (x :: xs) ++ tail) = none :: scan (some i) tail := by
  change scan prev ((some i,x) :: (run i xs ++ tail)) = _
  rw [scan,if_neg fresh,continued]

/-- Changing the size and contents of a nonempty query leaves every
    token and marker in place, even at an adjacent span boundary. -/
theorem replace (i a b : Nat) (xs ys : List Nat) (pre post : List Tagged) :
    scan none (pre ++ (run i (a :: xs) ++ post)) =
      scan none (pre ++ (run i (b :: ys) ++ post)) := by
  rw [append,append pre (run i (b :: ys) ++ post)]
  change _ ++ scan _ ((some i,a) :: (run i xs ++ post)) =
    _ ++ scan _ ((some i,b) :: (run i ys ++ post))
  simp only [scan,continued]

theorem rename (f : Nat → Nat) (ts : List Tagged) (prev : Option Nat) :
    scan prev (ts.map fun t => (t.1,f t.2)) = (scan prev ts).map (Option.map f) := by
  induction ts generalizing prev with
  | nil => rfl
  | cons t ts ih =>
    rcases t with ⟨_|i,x⟩ <;> simp [scan,ih]
    split <;> rfl

/-- Folding two different names can hide a change to a protected token. -/
theorem folding_collision {f : Nat → Nat} {a b : Nat} (diff : a ≠ b) (same : f a = f b) :
    scan none [(none,a)] ≠ scan none [(none,b)] ∧
    scan none [(none,f a)] = scan none [(none,f b)] := by
  simp [scan,diff,same]

#print axioms first_match
#print axioms same_outside
#print axioms replace
#print axioms folding_collision
end ScriptSkeleton
