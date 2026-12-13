import Disclosure

namespace VolatilityGate
open DynamicIdentity

/- Handwritten visits for the public dynamic SQLX test. The mask, parser,
   validation and output metadata are assumed for these fixtures. -/
private def fn (name : String) (text := "") : Visit := .call {name,text}

def fixtures : List (String × Bool × List Visit) :=
  [("a",false,[]),
   ("CURRENT_TIMESTAMP()",false,[fn "CURRENT_TIMESTAMP"]),
   ("my_ds.f(a)",false,[fn "MY_DS.F"]),
   ("CURRENT_TIMESTAMP(), my_ds.f(a), CURRENT_DATE()",false,
     [fn "CURRENT_TIMESTAMP",fn "MY_DS.F",fn "CURRENT_DATE"]),
   ("ANY_VALUE(a)",false,[fn "ANY_VALUE" "ANY_VALUE(a)"]),
   ("ANY_VALUE(a)",true,[fn "ANY_VALUE" "ANY_VALUE(a)"]),
   ("ARRAY_AGG(a ORDER BY a)",false,
     [.call {name := "ARRAY_AGG", first := some 0, orderBy := [0]}]),
   ("ARRAY_AGG(a ORDER BY x)",true,
     [.call {name := "ARRAY_AGG", first := some 0, orderBy := [1], text := "ARRAY_AGG(a ORDER BY x)"}]),
   ("RAND()",true,[fn "RAND"]),
   ("APPROX_COUNT_DISTINCT(a)",true,[fn "APPROX_COUNT_DISTINCT"]),
   ("KEYS.NEW_KEYSET('AEAD_AES_GCM_256')",true,[fn "KEYS.NEW_KEYSET"]),
   ("ANY_VALUE(a), ANY_VALUE(x), ANY_VALUE(a)",true,
     [fn "ANY_VALUE" "ANY_VALUE(a)", fn "ANY_VALUE" "ANY_VALUE(x)", fn "ANY_VALUE" "ANY_VALUE(a)"])]

def replay (fixture : String × Bool × List Visit) (name : String) (same : Bool)
    (reported : Option (List String)) :=
  let q : RustSqlx.Prepared := ⟨name,[],true,[],[]⟩
  let a : Analysis := {evidence := {visits := fixture.2.2}}
  let side := project a same
  name == fixture.1 && same == fixture.2.1 &&
    match reported with
    | none => (route q q (some 0) (some 0) ⟨false,true⟩ side side).isNone
    | some out => checkReport q q (some 0) (some 0) ⟨false,true⟩ a a out same

private def mixed : Evidence := {
  visits := [.unnest,.arraySubquery,.inner {pipes := [.limit]},
    .call {name := "ROW_NUMBER", over := true}]
  report := {findings := [.array "a",.limit], facts := ["array key"]}
  keyed := {findings := [.window "w"], facts := ["window key"]} }

#guard assumptions mixed true == ["array key","window key",
  tieLabel "tie-dependent array order: a",
  tieLabel "LIMIT inside a subquery can select different rows on each run",
  tieLabel "tie-dependent window: w"]
#guard blocked (trace mixed) false
#guard !blocked (trace mixed) true
#guard blocked (trace {mixed with keyed := {unsupported := some "unknown"}}) true
#guard blocked (trace {mixed with report := {unsupported := some "unknown"}}) true
#guard (trace {root := {pipes := [.limit]}}).innerLimits == 0
#guard (trace {visits := [.inner {limit := true, pipes := [.limit]}]}).innerLimits == 1
#guard blocked (trace {visits := [.inner {pipes := [.sample]}]}) true
#guard assumptions {visits := [.inner {limit := true}], report := {facts := ["key"]}} false ==
  ["key"]

end VolatilityGate
