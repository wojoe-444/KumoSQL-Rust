import RustDeadline
import ClosedUnionProof
import IdentityProof

namespace ProverTime

def Before : Option Nat → Nat → Prop
  | none, _ => True
  | some d, t => t < d

theorem earlier_iff (x y : Option Nat) (n : Nat) :
    Before (earlier x y) n ↔ Before x n ∧ Before y n := by
  cases x <;> cases y <;> simp [earlier,Before] <;> omega

theorem own_iff (q : Request) (n : Nat) :
    Before (own q) n ↔
      ∀ d, q.duration = some d → q.start + d ≤ q.maximum → n < q.start + d := by
  unfold own
  cases h : q.duration <;> simp [Before]
  split <;> simp_all <;> omega

theorem enter_limit (s : Clock) (q : Request) :
    (enter s q).limit = earlier s.limit (own q) := by
  cases h : q.duration with
  | none => cases hs : s.limit <;> simp [enter,h,own,earlier,hs]
  | some d => simp [enter,h]

theorem enter_hit (s : Clock) (q : Request) :
    (enter s q).hit = false ↔ s.hit = false ∧
    (q.duration ≠ none → Before (enter s q).limit q.installedAt) := by
  cases h : q.duration with
  | none => simp [enter,h]
  | some d =>
    simp [enter,h]
    cases earlier s.limit (own q) <;> simp [Before]

theorem restore (s current : Clock) (q : Request) :
    leave s current q = if q.duration = none then current
    else { s with ticks := current.ticks } := by
  cases h : q.duration <;> simp [leave,h]

theorem expired_iff (s : Clock) (now : Nat) :
    expired s now = false ↔ s.hit = false ∧ Before s.limit now := by
  cases h : s.limit <;> cases b : s.hit <;> simp [expired,h,b,Before]

theorem tick_iff (s : Clock) (now : Nat) :
    (tick s now).2 = true ↔ s.limit ≠ none ∧
      (s.hit = true ∨ (s.ticks + 1) % (2^32) % 32 = 0 ∧ ¬Before s.limit now) := by
  cases h : s.limit <;> cases b : s.hit <;> simp [tick,h,b,expired,Before]
  split <;> simp_all

theorem tick_wrap (s : Clock) (d now : Nat) (limit : s.limit = some d)
    (counter : s.ticks = 2^32 - 1) (fresh : s.hit = false) :
    (tick s now).1.ticks = 0 ∧ ((tick s now).2 = true ↔ d ≤ now) := by
  simp [tick,limit,counter,fresh,readClock,expired]

mutual
/-- Clock readings an event can act on. A nested guard's own entry
    readings never reach the outer state: drop restores it. -/
def reads : Poll → List Nat
  | .direct n | .step n => [n]
  | .nested _ inner => readsAll inner

def readsAll : List Poll → List Nat
  | [] => []
  | p :: ps => reads p ++ readsAll ps
end

theorem enter_none (s : Clock) (q : Request) (h : q.duration = none) : enter s q = s := by
  simp [enter,h]

theorem polls_cons (s : Clock) (p : Poll) (ps : List Poll) :
    polls s (p :: ps) = polls (poll s p) ps := by
  simp [polls]

theorem poll_nested (s : Clock) (q : Request) (inner : List Poll) :
    poll s (.nested q inner) =
      if q.duration = none then polls s inner else { s with ticks := (polls (enter s q) inner).ticks } := by
  rw [poll,restore]
  split
  · rename_i h; rw [enter_none _ _ h]
  · rfl

mutual
theorem limit_poll : ∀ (p : Poll) (s : Clock), (poll s p).limit = s.limit
  | .direct _, s => by simp [poll,readClock]
  | .step _, s => by
    simp [poll,tick]
    repeat' first | rfl | split
  | .nested q inner, s => by
    rw [poll_nested]
    split
    · exact limit_polls inner s
    · rfl

theorem limit_polls : ∀ (ps : List Poll) (s : Clock), (polls s ps).limit = s.limit
  | [], _ => by simp [polls]
  | p :: ps, s => by rw [polls_cons,limit_polls ps,limit_poll p]
end

mutual
theorem sticky_poll : ∀ (p : Poll) (s : Clock), s.hit = true → (poll s p).hit = true
  | .direct _, s, h => by simp [poll,readClock,expired,h]
  | .step _, s, h => by
    simp [poll,tick,h]
    split <;> simp [h]
  | .nested q inner, s, h => by
    rw [poll_nested]
    split
    · exact sticky_polls inner s h
    · exact h

theorem sticky_polls : ∀ (ps : List Poll) (s : Clock), s.hit = true → (polls s ps).hit = true
  | [], _, h => by simpa [polls] using h
  | p :: ps, s, h => by rw [polls_cons]; exact sticky_polls ps _ (sticky_poll p s h)
end

mutual
theorem live_poll : ∀ (p : Poll) (s : Clock), s.hit = false →
    (∀ t ∈ reads p, Before s.limit t) → (poll s p).hit = false
  | .direct n, s, h, early => (expired_iff ..).mpr ⟨h,early n (by simp [reads])⟩
  | .step n, s, h, early => by
    have hn : Before s.limit n := early n (by simp [reads])
    simp [poll,tick,h]
    split
    · exact h
    split
    · simp only [readClock,expired_iff]; exact ⟨trivial,hn⟩
    · rfl
  | .nested q inner, s, h, early => by
    rw [poll_nested]
    split
    · exact live_polls inner s h (by simpa [reads] using early)
    · exact h

theorem live_polls : ∀ (ps : List Poll) (s : Clock), s.hit = false →
    (∀ t ∈ readsAll ps, Before s.limit t) → (polls s ps).hit = false
  | [], _, h, _ => by simpa [polls] using h
  | p :: ps, s, h, early => by
    rw [polls_cons]
    refine live_polls ps _ (live_poll p s h fun t m => early t (by simp [readsAll,m])) ?_
    rw [limit_poll]
    exact fun t m => early t (by simp [readsAll,m])
end

theorem poll_limit (s : Clock) (p : Poll) : (poll s p).limit = s.limit := limit_poll p s

theorem poll_sticky (s : Clock) (p : Poll) (h : s.hit = true) : (poll s p).hit = true :=
  sticky_poll p s h

theorem poll_live (s : Clock) (p : Poll) (h : s.hit = false)
    (early : ∀ t ∈ reads p, Before s.limit t) : (poll s p).hit = false :=
  live_poll p s h early

theorem before_mono {limit : Option Nat} {i j : Nat} (ij : i ≤ j)
    (early : Before limit j) : Before limit i := by
  cases limit <;> simp_all [Before] <;> omega

theorem trace_limit (s : Clock) (ps : List Poll) : (polls s ps).limit = s.limit :=
  limit_polls ps s

theorem trace_sticky (s : Clock) (ps : List Poll) (h : s.hit = true) :
    (polls s ps).hit = true :=
  sticky_polls ps s h

/-- The final check catches expiry even if no amortized read was due.
    The converse uses only that earlier observations are no later than now. -/
theorem trace_iff (s : Clock) (ps : List Poll) (now : Nat)
    (order : ∀ t ∈ readsAll ps, t ≤ now) :
    expired (polls s ps) now = false ↔ s.hit = false ∧ Before s.limit now := by
  rw [expired_iff,trace_limit]
  constructor
  · rintro ⟨live,before⟩
    exact ⟨Bool.eq_false_iff.mpr fun h => by rw [trace_sticky s ps h] at live; contradiction,before⟩
  · rintro ⟨live,before⟩
    exact ⟨live_polls ps s live fun t m => before_mono (order t m) before,before⟩

def Success (k : Status) := k = .proven ∨ k = .conditional

theorem expired_result (s : Clock) (n : Nat) (v : Verdict) (h : expired s n = true) :
    settle s n v = if v.status = .different then { v with conditions := [] }
      else { timedOut := true } := by
  simp [settle,h]

theorem settled_iff (s : Clock) (n : Nat) (v : Verdict) (k : Status) (ok : Success k) :
    (settle s n v).status = k ↔ expired s n = false ∧ v.status = k := by
  cases e : expired s n
  · simp [settle,e]
  · rw [expired_result _ _ _ e]
    rcases ok with rfl|rfl <;> split <;> simp_all

theorem fallback_iff (g : Gates) (v : Verdict) : fallback g v = true ↔
    g.structuralOnly = false ∧ g.reliesOnOutput = false ∧ v.timedOut = false ∧
    (v.status = .unknown ∨ v.status = .conditional) ∧
    (g.rewritten = true → g.originalsAccepted = true) := by
  simp [fallback]
  grind

theorem expired_no_fallback (s : Clock) (n : Nat) (v : Verdict) (g : Gates)
    (h : expired s n = true) : fallback g (settle s n v) = false := by
  rw [expired_result _ _ _ h]
  split <;> simp_all [fallback]

def Live (s : Clock) (q : Request) (now : Nat) : Prop :=
  s.hit = false ∧ Before s.limit now ∧
  ∀ d, q.duration = some d → q.start + d ≤ q.maximum → now < q.start + d

theorem scope_iff (s : Clock) (q : Request) (now : Nat) (lt : q.installedAt ≤ now) :
    (enter s q).hit = false ∧ Before (enter s q).limit now ↔ Live s q now := by
  have back := @before_mono (enter s q).limit _ _ lt
  rw [enter_hit]
  unfold Live
  rw [← own_iff,← earlier_iff,← enter_limit]
  grind

theorem parser_iff (s : Clock) (q : Request) (ps : List Poll) (n : Nat) (v : Verdict)
    (k : Status) (ok : Success k) (start : q.installedAt ≤ n)
    (order : ∀ t ∈ readsAll ps, t ≤ n) :
    (parser s q ps n v).status = k ↔ Live s q n ∧ v.status = k := by
  rw [parser,settled_iff _ _ _ _ ok,trace_iff _ _ _ order,scope_iff _ _ _ start]

/-- No ordering assumption is needed to rule out success once the
    caller's clock bound has been reached at the settlement read. -/
theorem outer_expired (s : Clock) (q : Request) (ps : List Poll) (n : Nat) (v : Verdict)
    (late : ¬Before s.limit n) : ¬Success (parser s q ps n v).status := by
  intro ok
  have h := ((settled_iff _ _ _ _ ok).mp (show (settle (polls (enter s q) ps) n v).status =
    (parser s q ps n v).status from rfl)).1
  rw [expired_iff,trace_limit,enter_limit,earlier_iff] at h
  exact late h.2.1

theorem identity_iff (s : Clock) (q : Request) (first : Nat) (ps : List Poll) (n : Nat)
    (v : Verdict) (k : Status) (ok : Success k) (start : q.installedAt ≤ n)
    (first_le : first ≤ n) (order : ∀ t ∈ readsAll ps, t ≤ n) :
    (identity s q first ps n v).status = k ↔ Live s q n ∧ v.status = k := by
  rw [← parser_iff s q (.direct first :: ps) n v k ok start (by
    intro t mem
    simp only [readsAll,reads,List.singleton_append,List.mem_cons] at mem
    rcases mem with rfl | h
    · exact first_le
    · exact order t h)]
  simp only [identity,parser,polls_cons,poll]
  split
  · rename_i hit
    rw [settled_iff _ _ _ _ ok,settled_iff _ _ _ _ ok]
    simp [expired,hit,trace_sticky _ ps hit]
  · rfl

theorem parsed_eq (s : Clock) (q : Request) (first : Nat) (ps : List Poll) (n : Nat)
    (v : Verdict) (g : Option Gates) :
    (parsed s q first ps n v g).1 = identity s q first ps n v := by
  unfold parsed identity
  dsimp only
  split <;> cases g <;> rfl

theorem parsed_iff (s : Clock) (q : Request) (first : Nat) (ps : List Poll) (n : Nat)
    (v : Verdict) (g : Option Gates) (k : Status) (ok : Success k) (start : q.installedAt ≤ n)
    (first_le : first ≤ n) (order : ∀ t ∈ readsAll ps, t ≤ n) :
    (parsed s q first ps n v g).1.status = k ↔ Live s q n ∧ v.status = k := by
  rw [parsed_eq,identity_iff _ _ _ _ _ _ _ ok start first_le order]

/-- The earlier bound reappears on a fresh read after a nested deadline
    is dropped, even if the inner hit flag has just been restored. -/
theorem outer_rechecked (saved inner : Clock) (q : Request) (installed : q.duration ≠ none)
    (n : Nat) (late : ¬Before saved.limit n) : expired (leave saved inner q) n = true := by
  rw [← Bool.not_eq_false]
  simp [expired_iff,restore,installed,late]

theorem zero_blocks (s : Clock) (start maximum installed now : Nat)
    (fits : start ≤ maximum) (past : start ≤ now) :
    ¬Live s ⟨start,some 0,maximum,installed⟩ now := by
  simp [Live] <;> omega

open DynamicIdentity

def proposed (labels : Option (List String)) : Verdict :=
  match labels with
  | none => {}
  | some xs => { status := .proven, method := some "identical", assumptions := xs }

/-- Assume the candidate success projection of dynamic_identity_within.
    Refusals are collapsed to Unknown for this success-only statement. -/
theorem dynamic_success {α : Type} [DecidableEq α] (x y : α) (o : Options) (a b : Side)
    (s : Clock) (q : Request) (first : Nat) (ps : List Poll) (n : Nat)
    (start : q.installedAt ≤ n) (first_le : first ≤ n) (order : ∀ t ∈ readsAll ps, t ≤ n) :
    proven (identity s q first ps n (proposed (dynamic x y o a b))) = true ↔
      Live s q n ∧ x = y ∧ ∃ xs, Accepted o a b xs := by
  have succ : Success .proven := Or.inl rfl
  simp only [proven,beq_iff_eq,identity_iff _ _ _ _ _ _ _ succ start first_le order]
  have link (labels : Option (List String)) :
      (proposed labels).status = .proven ↔ ∃ out, labels = some out := by
    cases labels <;> simp [proposed]
  simp [link,dynamic_iff]
  exact fun _ _ => ⟨fun ⟨_,xs,h,_⟩ => ⟨xs,h⟩, fun ⟨xs,h⟩ => ⟨_,xs,h,rfl⟩⟩

open ClosedKeys ClosedUnion

def closedCandidate (rows : Option Nat) : Verdict :=
  if rows.isSome then { status := .proven, method := some "closed query evaluation" } else {}

/-- Conditional on reaching the closed branch and the modeled observations,
    a settled positive result needs both a live attempt and a typed bag match. -/
theorem closed_success (l r : Tree) (names : Bool) (c : Codec) (faithful : Faithful c)
    (s : Clock) (q : Request) (first : Nat) (ps : List Poll) (n : Nat) (g : Gates)
    (start : q.installedAt ≤ n) (first_le : first ≤ n) (order : ∀ t ∈ readsAll ps, t ≤ n) :
    proven (parsed s q first ps n
      (closedCandidate (prove c names (run l) (run r))) (some g)).1 = true ↔
      Live s q n ∧ ∃ count, ClosedUnion.verify names l r count = true := by
  have succ : Success .proven := Or.inl rfl
  simp only [proven,beq_iff_eq,parsed_iff _ _ _ _ _ _ _ _ succ start first_le order,
    ← ClosedUnion.projected_iff c faithful]
  cases prove c names (run l) (run r) <;> simp [closedCandidate]

/-- An unsampled hot-loop step can miss expiry. Settlement still refuses. -/
theorem skipped_poll :
    let s : Clock := { limit := some 10 }
    (tick s 10).2 = false ∧
    (settle (tick s 10).1 10 { status := .proven }).status = .unknown := by
  decide

#print axioms earlier_iff
#print axioms own_iff
#print axioms enter_limit
#print axioms enter_hit
#print axioms restore
#print axioms expired_iff
#print axioms tick_iff
#print axioms tick_wrap
#print axioms enter_none
#print axioms polls_cons
#print axioms poll_nested
#print axioms limit_polls
#print axioms sticky_polls
#print axioms live_polls
#print axioms poll_limit
#print axioms poll_sticky
#print axioms poll_live
#print axioms before_mono
#print axioms trace_limit
#print axioms trace_sticky
#print axioms trace_iff
#print axioms expired_result
#print axioms settled_iff
#print axioms fallback_iff
#print axioms expired_no_fallback
#print axioms scope_iff
#print axioms parser_iff
#print axioms outer_expired
#print axioms identity_iff
#print axioms parsed_eq
#print axioms parsed_iff
#print axioms outer_rechecked
#print axioms zero_blocks
#print axioms dynamic_success
#print axioms closed_success
#print axioms skipped_poll

end ProverTime
