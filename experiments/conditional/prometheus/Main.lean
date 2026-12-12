import Replay

open Prometheus

def order (key : Cell) (payload := "x") : Order := ⟨none, key, none, payload⟩

def isolated (missing : Fact) (db : Database) : Prop :=
  (∀ fact ∈ joinCase.authorized.erase missing, Holds db fact) ∧ ¬ Holds db missing ∧
    bag db joinCase.start (.text "x") ≠ bag db joinCase.goal (.text "x")

theorem joinWitnesses :
    isolated .present ⟨[order none], [], []⟩ ∧
    isolated .covered ⟨[order (some 1)], [], []⟩ ∧
    isolated .oneParent ⟨[order (some 1)], [some 1, some 1], []⟩ ∧
    isolated .oneActive ⟨[order (some 1)], [some 1], [(some 1, true), (some 1, true)]⟩ := by
  refine ⟨?_, ?_, ?_, ?_⟩
  all_goals
    refine ⟨?_, ?_, by decide⟩
    all_goals simp [joinCase, Holds, referenced, order, parents, active]

#print axioms joinWitnesses

def ensure (name : String) (result : Bool) : IO Unit := do
  unless result do throw (IO.userError ("failed: " ++ name))

def readCert (req : Request) : IO (List String) := do
  return linesOf (← IO.FS.readFile ("certs/" ++ req.name ++ ".cert"))

def reject (label : String) (req : Request) (lines : List String) : IO Unit := do
  ensure label (check req lines).isNone
  IO.println ("rejected: " ++ label)

def suite : IO Unit := do
  for req in casesByName do
    let lines ← readCert req
    let some used := check req lines | throw (IO.userError ("failed: " ++ req.name))
    ensure "exact premises" (used.length == req.authorized.length &&
      req.authorized.all (fun fact => used.contains fact))
    IO.println ("accepted: " ++ header req used)
    for fact in req.authorized do
      reject (req.name ++ " retract " ++ factId fact)
        {req with authorized := req.authorized.erase fact} lines

  let [claim, first, second] ← readCert countCase | throw (IO.userError "bad count trace")
  let [_, other] ← readCert filterCase | throw (IO.userError "bad filter trace")
  let count := [claim, first, second]
  let nested := {countCase with name := "nested", start := ⟨.nonnull .scan, .countKey⟩}
  let longer := ["nested@1/successful-bags-v1|conditional|orders.customer_id:NOT_NULL",
    "expose|nested@1/successful-bags-v1|nonnull/orders:countKey|nonnull/nonnull/orders:countAll|n:INT64!|",
    "collapse|nested@1/successful-bags-v1|nonnull/nonnull/orders:countAll|nonnull/orders:countAll|n:INT64!|",
    second.replace (scope countCase) (scope nested)]
  ensure "three-step replay" (check nested longer == some [.present])
  let attack := fun label => reject label countCase
  reject "stale snapshot" {countCase with snapshot := 2} count
  reject "wrong goal" {countCase with goal := ⟨.scan, .countKey⟩} count
  reject "wrong authorized fact" {countCase with authorized := [.uniqueId]} count
  attack "changed intermediate scope" [claim, first.replace "successful" "all", second]
  attack "changed intermediate type" [claim, first.replace "INT64" "STRING", second]
  attack "changed intermediate alias" [claim, first.replace "n:" "N:", second]
  attack "changed intermediate nullability" [claim, first.replace "!" "?", second]
  attack "relabel scoped" [claim.replace "conditional" "scoped", first, second]
  attack "relabel unconditional" [claim.replace "conditional" "unconditional", first, second]
  attack "hide premise" [claim.replace (factId .present) "", first, second]
  for (label, replacement) in [("self-justifying premise", "step:2"),
      ("wrong table", "customers.customer_id:NOT_NULL"), ("wrong column", "orders.order_id:NOT_NULL")] do
    attack label (count.map (fun line => line.replace (factId .present) replacement))
  attack "circular edge" [claim, first, second.replace "|orders:countAll|" "|orders:countKey|"]
  attack "foreign edge" [claim, first, other]
  attack "retargeted splice" [claim, first, other.replace (scope filterCase) (scope countCase)]
  attack "truncated" [claim, first]
  attack "reordered" [claim, second, first]
  attack "extra step" (count ++ [second])
  attack "unknown rule" [claim, first.replace "expose" "assume", second]
  attack "extra field" [claim, first ++ "|trusted", second]
  let join ← readCert joinCase
  reject "changed predicate" joinCase (join.map (fun line => line.replace "ONE_ACTIVE" "ONE_INACTIVE"))
  reject "foreign reachability" joinCase
    (join.map (fun line => line.replace "@orders.customer_id" "@orders.order_id"))

  let good : Database := ⟨[order (some 1), order (some 1), order (some 2) "y"],
    [some 1, some 2, some 3, some 3], [(some 1, true), (some 1, false), (some 1, false),
      (some 2, none), (some 3, true), (some 3, true)]⟩
  for query in [joinCase.start, joinCase.goal] do
    ensure "duplicate payloads" (bag good query (.text "x") == 2 && bag good query (.text "y") == 1)
  let balanced : Database := ⟨[order (some 1), order (some 2) "y"], [some 1, some 1], []⟩
  ensure "equal totals but different bags" ((rows balanced .tagged).length == balanced.orders.length &&
    bag balanced joinCase.start (.text "y") != bag balanced joinCase.goal (.text "y"))
  let bad : Database := ⟨[order none, order none], [], []⟩
  for (req, value) in [(countCase, Value.total 0), (filterCase, .single none),
      (distinctCase, .pair none none)] do
    ensure "missing contract witness" (bag bad req.start value != bag bad req.goal value)
  ensure "NULLs group" (bag bad groupCase.start (.single none) == 1)
  IO.println "bag controls passed"

def main (args : List String) : IO UInt32 := do
  match args with
  | [] => suite; return 0
  | [name] =>
    let some req := casesByName.find? (fun req => req.name == name) | return 2
    let lines := linesOf (← (← IO.getStdin).readToEnd)
    let some used := check req lines | IO.println "unknown: invalid certificate"; return 1
    IO.println ("accepted: " ++ header req used)
    return 0
  | _ => return 2
