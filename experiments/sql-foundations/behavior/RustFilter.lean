import FilterInput

/- Generated from containment.rs and volatile.rs with --filters. -/
namespace FilterRule

def placement (selectRoot limited piped : Bool) : Placement :=
  if !selectRoot then .unchanged else if limited || piped then .trailing else .early

def aggregate (c : Call) := !c.over && (["COUNT", "SUM", "MIN", "MAX", "AVG", "COUNTIF", "LOGICAL_AND", "LOGICAL_OR", "BIT_AND", "BIT_OR", "BIT_XOR", "ANY_VALUE", "ARRAY_AGG", "STRING_AGG", "ARRAY_CONCAT_AGG", "MAX_BY", "MIN_BY", "STDDEV", "STDDEV_POP", "STDDEV_SAMP", "VARIANCE", "VAR_POP", "VAR_SAMP", "CORR", "COVAR_POP", "COVAR_SAMP", "APPROX_COUNT_DISTINCT", "APPROX_QUANTILES", "APPROX_TOP_COUNT", "APPROX_TOP_SUM", "GROUPING"] : List String).contains c.baseName

def checksItem (test : Call → Bool) : Item → Bool
  | .expr xs => xs.any test
  | .star rs => rs.any (fun xs => xs.any test)
  | .qualified base rs => base.any test || rs.any (fun xs => xs.any test)

def checksRoot (q : Root) (test : Call → Bool) :=
  q.projection.any (checksItem test) || (q.having.any (fun xs => xs.any test)) || (q.qualify.any (fun xs => xs.any test))

def havingSlot (q : Root) :=
  q.grouped || q.projection.any (fun i => match i with
    | .expr xs => xs.any aggregate
    | _ => false)

def groups (q : Root) := q.grouped || checksRoot q aggregate
def windows (q : Root) := checksRoot q Call.over

def monotone (aggregated windowed : Bool) : Kind → Bool
  | .whereSlot => ((!aggregated) && (!windowed))
  | .having => (!windowed)
  | .qualify => true
  | .on | .projection => false

def step (l r : Root) (atRoot : Bool) (s : Slot) : Option Result :=
  let e := s.evidence
  if e.identical || e.sameFree then some ⟨false, []⟩
  else if e.sameFacts then some ⟨false, e.labels⟩
  else if !(atRoot && monotone ((groups l) || (groups r)) ((windows l) || (windows r)) s.kind) then none
  else if e.impliesFree then some ⟨true, []⟩
  else if e.impliesFacts then some ⟨true, e.labels⟩
  else none

def loop (l r : Root) : Nat → List Slot → Option Result
  | _, [] => some ⟨false, []⟩
  | prior, s :: ss => do
    let a ← step l r (prior == 0) s
    let b ← loop l r (prior - 1) ss
    return ⟨a.narrowed || b.narrowed, a.used ++ b.used⟩

def collect (l r : Root) (slots : List Slot) : Option (List String) := do
  if havingSlot l != havingSlot r || l.qualify.isSome != r.qualify.isSome then none else
    let n := 1 + (havingSlot l).toNat + l.qualify.isSome.toNat
    if slots.length < n then none else
      let result ← loop l r (slots.length - n) slots
      if result.narrowed then some result.used else none

end FilterRule
