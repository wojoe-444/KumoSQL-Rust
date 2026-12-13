import VolatilityInput

/- Projected from volatile.rs and smt.rs by --volatility. -/
namespace VolatilityGate

def perRow : List String := ["RAND", "GENERATE_UUID", "NEWID", "UUID", "KEYS.NEW_KEYSET"]
def stable : List String := ["CURRENT_DATE", "CURRENT_DATETIME", "CURRENT_TIME", "CURRENT_TIMESTAMP", "SESSION_USER", "CURRENT_USER"]
def ordered : List String := ["ANY_VALUE", "ARRAY_AGG", "STRING_AGG", "ARRAY_CONCAT_AGG", "MAX_BY", "MIN_BY"]
def approximate : List String := ["APPROX_COUNT_DISTINCT", "APPROX_QUANTILES", "APPROX_TOP_COUNT", "APPROX_TOP_SUM", "HLL_COUNT.MERGE", "HLL_COUNT.EXTRACT", "HLL_COUNT.INIT", "HLL_COUNT.MERGE_PARTIAL"]
def positional : List String := ["ROW_NUMBER", "NTILE", "LAG", "LEAD", "FIRST_VALUE", "LAST_VALUE", "NTH_VALUE", "ANY_VALUE"]

def base (name : String) := if "SAFE.".toList.isPrefixOf name.toList then String.mk (name.toList.drop 5) else name

def byWindow (c : Call) :=
  c.over && (positional.contains (base c.name) || c.orderedRows || c.named)

def hardCall (c : Call) :=
  let n := base c.name
  if byWindow c then false
  else if perRow.contains n then true
  else if stable.contains n || ordered.contains n then false
  else approximate.contains n || "APPROX_".toList.isPrefixOf n.toList || "HLL_COUNT.".toList.isPrefixOf n.toList

def tieCall (c : Call) :=
  let n := base c.name
  !byWindow c && !perRow.contains n && !stable.contains n && ordered.contains n && !c.decided

def hard (e : Trace) :=
  let sampling := e.samples.any (fun s => s != .absent)
  e.calls.any hardCall || sampling

def blocked (e : Trace) (same : Bool) :=
  let arrays := (e.expansion && e.constructed)
  let limits := (e.innerLimits > 0)
  let windows := (e.calls.any byWindow)
  let ties := e.calls.any tieCall || (arrays && e.arrayTie) ||
    (limits && !e.unsupported && e.limitTie) || (windows && e.windowTie)
  hard e || (arrays && e.unsupported) || (limits && e.unsupported) ||
    (windows && e.windowUnsupported) || (e.limit && !e.ordered) || (!same && ties)

end VolatilityGate
