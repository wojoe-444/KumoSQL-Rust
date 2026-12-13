import RustWarehouse

namespace Bounded

/-- The JSON observations used by the gate. The other case includes
    numbers without a u64 representation.
    Objects model decoded fields with unique keys. -/
inductive Json where
  | obj (fields : List (String × Json))
  | str (value : String)
  | uint (value : Nat)
  | arr (items : List Json)
  | bool (flag : Bool)
  | null
  | other

def field (v : Json) (k : String) : Option Json :=
  match v with
  | .obj fields => fields.lookup k
  | _ => none

def trim (s : String) : String :=
  let drop := fun xs : List Char => xs.dropWhile WarehouseText.trimSpace
  String.mk (drop (drop s.toList).reverse).reverse

def region (s : Option String) : Option String :=
  (s.map trim).filter (· != "")

/-- Decimal conversion abstracts Rust's parse::<u64> on a trimmed string.
    Accept one optional leading plus, and check the range after parsing. -/
def decimal (s : String) : Option Nat :=
  let ds := match s.toList with
    | '+' :: rest => String.mk rest
    | _ => s
  ds.toNat?.filter (· < 2^64)

structure Input where
  sql : String
  project : String
  location : Option String
  cap : Nat
  rows : Nat
  label : String
  cache : Bool

structure Reply where
  status : Nat
  body : Json

/-- Environment inputs. Neither a dry-run classification nor an estimate
    is supplied here. A missing reply models transport failure. -/
structure Env where
  firstToken : Bool
  reply : Option Reply
  secondToken : Bool

/-- Projected POST arguments up to and including the first execution call.
    Project names precede URL escaping. Credentials are never recorded. -/
inductive Post where
  | jobs (project sql : String) (location : Option String) (dryRun legacy : Bool)
  | queries (project sql : String) (location : Option String) (legacy cache : Bool)
      (billed : String) (page timeout : Nat) (label : String)
  deriving DecidableEq, Repr

end Bounded
