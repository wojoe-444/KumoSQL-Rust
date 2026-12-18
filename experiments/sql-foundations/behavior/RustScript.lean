import ScriptRoutines
import RustVerdict

/- Generated with --script from crates/kumosql-prover/src/equivalence.rs. Do not edit. -/
namespace RustScript
open ScriptRoutines

/-- `MASKED_PREMISE`. -/
def premise := "a masked Dataform expression compiles to the same deterministic SQL on both sides"

/-- `script_routine_calls_match`. A statement is read as the folded name of
    the function it creates and the dotted names of its calls in walk order. -/
def created (l r : List St) : List Name :=
  (l ++ r).filterMap fun s => s.creates.map fold

def localCalls (cs : List Name) (s : St) : List Name :=
  s.calls.filter fun n => cs.contains (fold n)

def routinesMatch (l r : List St) : Bool :=
  let cs := created l r
  if cs.isEmpty then true else
    ((l.length == r.length) && ((l.zip r).all fun p => localCalls cs p.1 == localCalls cs p.2))

/-- The parser's dispatch of one statement: its query, or its header and
    query, and the header's kind. -/
structure Shape (S H Q : Type) where
  query : S → Option Q
  header : S → Option (H × Q)
  view : H → Bool
  insert : H → Bool

/-- `statement_pair`, successful verdicts only. `fs` is the schema, `parsed`
    the assumptions of a Proven `prove_parsed`, `cols` a passing
    `columns_agree`, `order` the blockers and assumptions of
    `header_nondeterminism` and `gate` those of `statement_nondeterminism`. -/
def statementPair {S H Q F : Type} [DecidableEq S] [DecidableEq H] (p : Shape S H Q)
    (parsed : Option F → Bool → Q → Q → Option (List String))
    (cols : Option F → Bool → Q → Q → Bool)
    (order : Option F → H → Q → Q → List String × List String)
    (gate : Option F → S → List String × List String)
    (fs : Option F) (dynamic : Bool) (l r : S) : Option (List String) :=
  match p.query l, p.query r with
  | some a, some b => parsed fs dynamic a b
  | _, _ =>
    match p.header l, p.header r with
    | some (lh, lq), some (rh, rq) =>
      if lh ≠ rh then none else
      let view := p.view lh
      let inner := if (view && fs.isSome) then none else fs
      match parsed inner dynamic lq rq with
      | none => none
      | some xs =>
        if cols inner (!p.insert lh) lq rq then
          let (blockers, premises) := order inner lh lq rq
          if (!blockers.isEmpty) then none else some (PredicateVerdict.dedup (xs ++ premises))
        else none
    | _, _ =>
      if l = r then
        let (blocking, assumptions) := gate fs l
        if (!blocking.isEmpty) then none else
          some (if dynamic then assumptions ++ [premise] else assumptions)
      else none

/-- The loop of `prove_statements`: pair `i` is proven with the facts the
    writes `w` of the earlier statements leave. -/
def pairs {S W : Type} (pair : W → S → S → Option (List String)) (written : S → W)
    (union : W → W → W) : W → List S → List S → List String → Option (List String)
  | w, a :: as, b :: bs, acc =>
    match pair w a b with
    | some xs => pairs pair written union (union (union w (written a)) (written b)) as bs (acc ++ xs)
    | none => none
  | _, _, _, acc => some acc

/-- `prove_statements` after pairing and parsing, successful verdicts only.
    `single` is the verdict of a one-statement script and `render` the
    restoration of masked text. -/
def script {S W : Type} (pair : W → S → S → Option (List String))
    (single : S → S → Option (List String)) (written : S → W) (union : W → W → W)
    (empty : W) (routines : List S → List S → Bool) (render : String → String)
    (ls rs : List S) : Option (List String) :=
  if ls.length != rs.length then none else
  if ls.isEmpty then none else
  if (!routines ls rs) then none else
  let out :=
    if ls.length == 1 then
      match ls, rs with
      | a :: _, b :: _ => single a b
      | _, _ => none
    else (pairs pair written union empty ls rs []).map PredicateVerdict.dedup
  out.map (List.map render)

end RustScript
