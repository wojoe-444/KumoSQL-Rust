/-
  The BigQuery function catalog of the nondeterminism specification (namespace `BqNondet`).

  Each family cites the page of the BigQuery GoogleSQL reference it follows; NONDET.md quotes
  the sentences. Entries marked "inferred" have no sentence in the reference that says so.
  This file is the trust point of the specification: `Faithful B` says a model of BigQuery's
  built-ins classifies functions as BigQuery does.
-/
import BqNondet

namespace BqNondet

/-- Each call may return a different value.
    `RAND` [doc: mathematical_functions#rand], `GENERATE_UUID` [doc: utility-functions#generate_uuid],
    `KEYS.NEW_KEYSET` [doc: aead_encryption_functions#keysnew_keyset]; the other keyset
    functions that add a new key, `AEAD.ENCRYPT` (contrast `DETERMINISTIC_ENCRYPT`) and the
    generative `AI.*` functions are inferred. -/
def volatileFunctions : List String :=
  ["RAND", "GENERATE_UUID", "KEYS.NEW_KEYSET", "KEYS.NEW_WRAPPED_KEYSET", "KEYS.ROTATE_KEYSET",
   "KEYS.ROTATE_WRAPPED_KEYSET", "KEYS.REWRAP_KEYSET", "AEAD.ENCRYPT", "AI.GENERATE",
   "AI.GENERATE_BOOL", "AI.GENERATE_DOUBLE", "AI.GENERATE_INT", "AI.IF", "AI.SCORE",
   "AI.CLASSIFY", "AI.EMBED", "AI.SIMILARITY"]

/-- One value per statement: "set at the start of the query statement that contains this
    function" [doc: timestamp_functions#current_timestamp, date_functions#current_date];
    `CURRENT_DATETIME` and `CURRENT_TIME` are inferred from the same wording; `SESSION_USER`
    is the user running the query [doc: security_functions#session_user]; `CURRENT_USER` is
    inferred. -/
def perStatementFunctions : List String :=
  ["CURRENT_DATE", "CURRENT_DATETIME", "CURRENT_TIME", "CURRENT_TIMESTAMP", "SESSION_USER",
   "CURRENT_USER"]

/-- The class of a scalar function. `builtin` says whether a name is a BigQuery built-in;
    any other name calls a user-defined function. Built-ins outside the two lists are
    functions of their arguments. -/
def catalogFn (builtin : String → Bool) (f : String) : FnClass :=
  if f ∈ volatileFunctions then .volatile
  else if f ∈ perStatementFunctions then .perStatement
  else if builtin f then .deterministic
  else .routine

/-- Approximate results "instead of exact results" [doc: approximate_aggregate_functions];
    the `HLL_COUNT` functions are inferred. -/
def approximateAggregates : List String :=
  ["APPROX_COUNT_DISTINCT", "APPROX_QUANTILES", "APPROX_TOP_COUNT", "APPROX_TOP_SUM",
   "HLL_COUNT.INIT", "HLL_COUNT.MERGE", "HLL_COUNT.MERGE_PARTIAL", "HLL_COUNT.EXTRACT"]

/-- Results that depend on the order of the inputs: `ANY_VALUE` ("which row is chosen is
    nondeterministic") and `ARRAY_AGG` ("the order of elements in the returned array is
    arbitrary") [doc: aggregate_functions]; `STRING_AGG`, `ARRAY_CONCAT_AGG`, `MAX_BY` and
    `MIN_BY` are inferred. -/
def orderedAggregates : List String :=
  ["ANY_VALUE", "ARRAY_AGG", "STRING_AGG", "ARRAY_CONCAT_AGG", "MAX_BY", "MIN_BY"]

/-- Aggregates whose floating-point result depends on the order of summation: `SUM` and `AVG`
    ("the result is non-deterministic") [doc: aggregate_functions#sum, #avg]; the variance and
    correlation family is inferred. -/
def floatAggregates : List String :=
  ["SUM", "AVG", "STDDEV", "STDDEV_POP", "STDDEV_SAMP", "VARIANCE", "VAR_POP", "VAR_SAMP",
   "CORR", "COVAR_POP", "COVAR_SAMP"]

/-- The class of an aggregate over its input values. `isFloat` says whether a value is a
    floating-point number. -/
def catalogAgg {V : Type} (isFloat : V → Bool) (f : String) (vs : List V) : AggClass :=
  if f ∈ approximateAggregates then .approximate
  else if f ∈ orderedAggregates then .ordered
  else if f ∈ floatAggregates ∧ vs.any isFloat then .ordered
  else .bag

/-- Window functions that give every row of a peer group the same value (`RANK`, ...)
    [doc: numbering_functions]. Every other window function is read as positional:
    `ROW_NUMBER` ("the order of row numbers within their peer group is non-deterministic")
    [doc: numbering_functions#row_number], and the navigation functions (inferred). -/
def peerWindows : List String := ["RANK", "DENSE_RANK", "PERCENT_RANK", "CUME_DIST"]

def catalogWin (f : String) : WinClass :=
  if f ∈ peerWindows then .peers else .positional

/-- A model of BigQuery's built-ins classifies functions as the catalog does. -/
def Faithful {V : Type} (B : Builtins V) (builtin : String → Bool) (isFloat : V → Bool) : Prop :=
  B.fnClass = catalogFn builtin ∧ B.aggClass = catalogAgg isFloat ∧ B.winClass = catalogWin

/-- The catalog's aggregate classes depend on the multiset of inputs, as `Builtins` requires. -/
theorem catalogAgg_perm {V : Type} (isFloat : V → Bool) (f : String) {l₁ l₂ : List V}
    (p : l₁.Perm l₂) : catalogAgg isFloat f l₁ = catalogAgg isFloat f l₂ := by
  have h : l₁.any isFloat = l₂.any isFloat := by
    rw [Bool.eq_iff_iff, List.any_eq_true, List.any_eq_true]
    exact ⟨fun ⟨x, hx, hf⟩ => ⟨x, p.mem_iff.1 hx, hf⟩,
      fun ⟨x, hx, hf⟩ => ⟨x, p.mem_iff.2 hx, hf⟩⟩
  unfold catalogAgg
  rw [h]

end BqNondet
