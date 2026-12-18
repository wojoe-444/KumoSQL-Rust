import RustVerdict

/- Generated with --canonical from crates/kumosql-prover/src/smt.rs. Do not edit. -/
namespace RustCanonical
open PredicateVerdict

/-- What `prove_queries_within` reads besides the checked forms. -/
structure Exits where
  unordered : Bool
  closed : Bool
  proof : Option (List String)
  declared : List String → Bool
  notes : List String
  conditional : Option (List String)
  found : Bool

/-- The premises `fd_forms` records with the rewritten forms. -/
def premises {Q : Type} : Option (Q × Q × List String) → List String
  | some (_, _, ps) => ps
  | none => []

/-- `prove_queries_within`, successful verdicts only: the closed exit, a
    proven static proof, or a conditional proof with no counterexample.
    `forms` and `structural` are the assumptions and the structural-only flag
    of the checked forms, `fd` the result of `fd_forms`. -/
def within {Q : Type} (errors note : String) (forms : List String) (structural : Bool)
    (fd : Option (Q × Q × List String)) (e : Exits) : Option (List String) :=
  if e.unordered && e.closed then some (dedup (forms ++ [note, errors])) else
  match e.proof with
  | some xs =>
    let a := forms ++ xs ++ premises fd ++ [errors]
    some (dedup (if e.declared a then a ++ e.notes else a))
  | none =>
    if structural then none else
    match e.conditional with
    | some extra => if e.found then none else some (dedup (forms ++ extra ++ [errors]))
    | none => none

/-- The canonical exit of `static_proof_with`. `canon` is `canonicalize_query`
    under the pass's options: canonical text, canonical query and assumptions,
    or none on a refusal. `sorted q` holds when `q` has an ORDER BY. `==` on
    queries is Rust's `PartialEq`, which ignores identifier quoting. -/
def canonicalExit {Q : Type} [BEq Q] (canon : Q → Option (String × Q × List String))
    (sorted : Q → Bool) (unordered : Bool) (l r : Q) : Option (List String) :=
  match canon l with
  | none => none
  | some (lt, lq, la) =>
    match canon r with
    | none => none
    | some (rt, rq, ra) =>
      if ((!unordered) && ((!sorted l) || (!sorted r))) then none else
      if ((lt == rt) && (lq == rq)) then some (dedup (la ++ ra)) else none

end RustCanonical
