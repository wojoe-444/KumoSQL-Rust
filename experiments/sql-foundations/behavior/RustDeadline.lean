import DeadlineInput

/- Generated with --deadline. The trace abstracts work between checks
   by direct and amortized clock polls and nested scopes on one thread. -/
namespace ProverTime

def earlier (x y : Option Nat) :=
  match x, y with
  | some a, some b => some (min a b)
  | _, _ => x.orElse fun _ => y

def own (q : Request) : Option Nat := do
  let d ← q.duration
  if q.start + d ≤ q.maximum then some (q.start + d) else none

def enter (s : Clock) (q : Request) : Clock :=
  if q.duration.isNone then s else
  let limit := earlier s.limit (own q)
  let late := limit.any (fun d => decide (q.installedAt >= d))
  ⟨limit,s.hit || late,s.ticks⟩

def leave (saved current : Clock) (q : Request) : Clock :=
  if q.duration.isNone then current else
  ⟨saved.limit,saved.hit,current.ticks⟩

def expired (s : Clock) (now : Nat) :=
  if s.hit then true else
  match s.limit with
  | some d => decide (now >= d)
  | none => false

def readClock (s : Clock) (now : Nat) : Clock := ⟨s.limit,expired s now,s.ticks⟩

def tick (s : Clock) (now : Nat) : Clock × Bool :=
  if s.limit.isNone then (s,false)
  else if s.hit then (s,true)
  else
    let n := (s.ticks + 1) % (2^32)
    let next : Clock := ⟨s.limit,s.hit,n⟩
    if n % 32 == 0 then (readClock next now,expired next now) else (next,false)

mutual
def poll (s : Clock) : Poll → Clock
  | .direct now => readClock s now
  | .step now => (tick s now).1
  | .nested q inner => leave s (polls (enter s q) inner) q

def polls (s : Clock) : List Poll → Clock
  | [] => s
  | p :: ps => polls (poll s p) ps
end

def settle (s : Clock) (now : Nat) (v : Verdict) : Verdict :=
  if !expired s now then v
  else if v.status == .different then ⟨v.status,v.method,v.witness,v.assumptions,[],v.timedOut⟩
  else ⟨.unknown,none,none,[],[],true⟩

def proven (v : Verdict) : Bool := v.status == .proven

def fallback (g : Gates) (v : Verdict) : Bool :=
  !g.structuralOnly && !g.reliesOnOutput && !v.timedOut &&
  (v.status == .unknown || v.status == .conditional) &&
  (!g.rewritten || g.originalsAccepted)

/-- candidate is the outcome of the selected parse, dynamic, or
    restored parsed path before the outer settlement. -/
def parser (s : Clock) (q : Request) (work : List Poll) (now : Nat) (candidate : Verdict) :=
  settle (polls (enter s q) work) now candidate

/-- Dynamic identity and parsed attempts both read the clock before
    starting. The early return settles an unknown result. -/
def identity (s : Clock) (q : Request) (first : Nat) (work : List Poll)
    (now : Nat) (candidate : Verdict) :=
  let start := readClock (enter s q) first
  let result := if start.hit then ({} : Verdict) else candidate
  let finish := if start.hit then start else polls start work
  settle finish now result

def parsed (s : Clock) (q : Request) (first : Nat) (work : List Poll) (now : Nat)
    (candidate : Verdict) (forms : Option Gates) : Verdict × Bool :=
  let start := readClock (enter s q) first
  if start.hit then (settle start now {},false)
  else
    let finish := polls start work
    match forms with
    | none => (settle finish now candidate,false)
    | some g =>
      let v := settle finish now candidate
      (v,fallback g v)

end ProverTime
