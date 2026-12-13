import BoundedInput

/- Generated from kumosql-bq by --bounded. This trace ends at the
   first execution POST. A missing reply stops it after jobs.insert. -/
namespace Bounded

def count : Option Json → Option Nat
  | some (.str s) => decimal (trim s)
  | some (.uint n) => some n
  | _ => none

def failed (r : Reply) : Bool :=
  decide (r.status ≥ 400) || (field r.body "error").isSome

def stats (r : Reply) := (field r.body "statistics").getD (.obj [])
def query (r : Reply) := (field (stats r) "query").getD (.obj [])

def estimate (r : Reply) : Option Nat :=
  (count (field (stats r) "totalBytesProcessed")).orElse
    (fun _ => count (field (query r) "totalBytesProcessed"))

def kind (r : Reply) : Option String :=
  match field (query r) "statementType" with
  | some (.str s) => if s == "" then none else some s
  | _ => none

def permitted (r : Reply) (cap : Nat) : Bool :=
  !(failed r) && !((kind r).any (· != "SELECT")) &&
    !((estimate r).any (fun n => decide (n > cap)))

def localChecks (i : Input) : Bool :=
  WarehouseText.validateDefault i.sql && !(i.cap == 0) && !(i.rows == 0) &&
  !(i.label == "") && decide (i.label.length ≤ 63) &&
  i.label.toList.all (fun c => c.isLower || c.isDigit || c == '_' || c == '-') &&
  !(trim i.project == "")

def plan (i : Input) : Post :=
  .jobs i.project i.sql (region i.location) true false

def execute (i : Input) : Post :=
  .queries i.project i.sql (region i.location) false i.cache
    (toString i.cap) (min (i.rows + 1) 10000) 30000 i.label

def trace (i : Input) (e : Env) : List Post :=
  if localChecks i && e.firstToken then
    plan i :: (match e.reply with
      | some r => if permitted r i.cap && e.secondToken then [execute i] else []
      | none => [])
  else []

end Bounded
