import VolatilityInput
import RustRegistry

/- Projected from volatile.rs and smt.rs by --volatility. -/
namespace VolatilityGate

def perRow : List String := ["RAND", "GENERATE_UUID", "NEWID", "UUID", "KEYS.NEW_KEYSET", "KEYS.NEW_WRAPPED_KEYSET", "KEYS.ROTATE_KEYSET", "KEYS.ROTATE_WRAPPED_KEYSET", "AEAD.ENCRYPT", "KEYS.REWRAP_KEYSET", "AI.GENERATE", "AI.GENERATE_BOOL", "AI.GENERATE_DOUBLE", "AI.GENERATE_INT", "AI.IF", "AI.SCORE", "AI.CLASSIFY", "AI.EMBED", "AI.SIMILARITY"]
def stable : List String := ["CURRENT_DATE", "CURRENT_DATETIME", "CURRENT_TIME", "CURRENT_TIMESTAMP", "SESSION_USER", "CURRENT_USER"]
def ordered : List String := ["ANY_VALUE", "ARRAY_AGG", "STRING_AGG", "ARRAY_CONCAT_AGG", "MAX_BY", "MIN_BY"]
def approximate : List String := ["APPROX_COUNT_DISTINCT", "APPROX_QUANTILES", "APPROX_TOP_COUNT", "APPROX_TOP_SUM", "HLL_COUNT.MERGE", "HLL_COUNT.EXTRACT", "HLL_COUNT.INIT", "HLL_COUNT.MERGE_PARTIAL"]
def positional : List String := ["ROW_NUMBER", "NTILE", "LAG", "LEAD", "FIRST_VALUE", "LAST_VALUE", "NTH_VALUE", "ANY_VALUE"]
def aggregates : List String := ["COUNT", "SUM", "MIN", "MAX", "AVG", "COUNTIF", "LOGICAL_AND", "LOGICAL_OR", "BIT_AND", "BIT_OR", "BIT_XOR", "ANY_VALUE", "ARRAY_AGG", "STRING_AGG", "ARRAY_CONCAT_AGG", "MAX_BY", "MIN_BY", "STDDEV", "STDDEV_POP", "STDDEV_SAMP", "VARIANCE", "VAR_POP", "VAR_SAMP", "CORR", "COVAR_POP", "COVAR_SAMP", "APPROX_COUNT_DISTINCT", "APPROX_QUANTILES", "APPROX_TOP_COUNT", "APPROX_TOP_SUM", "GROUPING"]
def builtins : List String := ["ABS", "ACOS", "ASIN", "ATAN", "ATAN2", "CEIL", "CEILING", "COS", "COSH", "DIV", "EXP", "FLOOR", "GREATEST", "LEAST", "LN", "LOG", "LOG10", "MOD", "POW", "POWER", "ROUND", "SAFE_DIVIDE", "SAFE_MULTIPLY", "SAFE_ADD", "SAFE_SUBTRACT", "SAFE_NEGATE", "SIGN", "SIN", "SINH", "SQRT", "TAN", "TANH", "TRUNC", "IEEE_DIVIDE", "IS_INF", "IS_NAN", "COALESCE", "IFNULL", "IF", "NULLIF", "NULLIFZERO", "ZEROIFNULL", "CONCAT", "LENGTH", "CHAR_LENGTH", "CHARACTER_LENGTH", "BYTE_LENGTH", "LOWER", "UPPER", "LTRIM", "RTRIM", "TRIM", "LPAD", "RPAD", "REPLACE", "REPEAT", "REVERSE", "SUBSTR", "SUBSTRING", "STRPOS", "STARTS_WITH", "ENDS_WITH", "CONTAINS_SUBSTR", "INSTR", "LEFT", "RIGHT", "SPLIT", "REGEXP_CONTAINS", "REGEXP_EXTRACT", "REGEXP_EXTRACT_ALL", "REGEXP_REPLACE", "REGEXP_INSTR", "FORMAT", "INITCAP", "ASCII", "CHR", "CODE_POINTS_TO_STRING", "TO_CODE_POINTS", "TO_BASE64", "FROM_BASE64", "TO_HEX", "FROM_HEX", "MD5", "SHA1", "SHA256", "SHA512", "FARM_FINGERPRINT", "NORMALIZE", "NORMALIZE_AND_CASEFOLD", "SOUNDEX", "TRANSLATE", "UNICODE", "COLLATE", "DATE", "DATETIME", "TIME", "TIMESTAMP", "DATE_ADD", "DATE_SUB", "DATE_DIFF", "DATE_TRUNC", "DATETIME_ADD", "DATETIME_SUB", "DATETIME_DIFF", "DATETIME_TRUNC", "TIMESTAMP_ADD", "TIMESTAMP_SUB", "TIMESTAMP_DIFF", "TIMESTAMP_TRUNC", "TIME_ADD", "TIME_SUB", "TIME_DIFF", "TIME_TRUNC", "FORMAT_DATE", "FORMAT_DATETIME", "FORMAT_TIMESTAMP", "FORMAT_TIME", "PARSE_DATE", "PARSE_DATETIME", "PARSE_TIMESTAMP", "PARSE_TIME", "UNIX_DATE", "UNIX_SECONDS", "UNIX_MILLIS", "UNIX_MICROS", "DATE_FROM_UNIX_DATE", "TIMESTAMP_SECONDS", "TIMESTAMP_MILLIS", "TIMESTAMP_MICROS", "LAST_DAY", "EXTRACT", "GENERATE_ARRAY", "GENERATE_DATE_ARRAY", "GENERATE_TIMESTAMP_ARRAY", "ARRAY_LENGTH", "ARRAY_TO_STRING", "ARRAY_REVERSE", "ARRAY_CONCAT", "ARRAY_FIRST", "ARRAY_LAST", "ARRAY_SLICE", "ARRAY_INCLUDES", "OFFSET", "ORDINAL", "SAFE_OFFSET", "SAFE_ORDINAL", "TO_JSON", "TO_JSON_STRING", "JSON_EXTRACT", "JSON_EXTRACT_SCALAR", "JSON_QUERY", "JSON_VALUE", "JSON_EXTRACT_ARRAY", "JSON_QUERY_ARRAY", "JSON_VALUE_ARRAY", "PARSE_JSON", "JSON_TYPE", "INT64", "FLOAT64", "BOOL", "STRING", "LAX_INT64", "LAX_FLOAT64", "LAX_BOOL", "LAX_STRING", "ST_GEOGPOINT", "ST_DISTANCE", "ST_CONTAINS", "ST_INTERSECTS", "ST_ASTEXT", "ST_GEOGFROMTEXT", "NET.HOST", "NET.REG_DOMAIN", "NET.PUBLIC_SUFFIX", "BIT_COUNT", "RANGE", "RANGE_START", "RANGE_END", "STRUCT", "ARRAY", "CAST", "SAFE_CAST", "FORMAT_NUMBER", "DATE_BUCKET", "DATETIME_BUCKET", "TIMESTAMP_BUCKET", "JUSTIFY_DAYS", "JUSTIFY_HOURS", "JUSTIFY_INTERVAL", "MAKE_INTERVAL", "ROW_NUMBER", "RANK", "DENSE_RANK", "PERCENT_RANK", "CUME_DIST", "NTILE", "LAG", "LEAD", "FIRST_VALUE", "LAST_VALUE", "NTH_VALUE", "PERCENTILE_CONT", "PERCENTILE_DISC", "EDIT_DISTANCE", "ERROR"]

def base (name : String) := if "SAFE.".toList.isPrefixOf name.toList then String.mk (name.toList.drop 5) else name

def byWindow (c : Call) :=
  c.over && (positional.contains (base c.name) || c.orderedRows || c.named)

def hardCall (c : Call) :=
  let n := base c.name
  if byWindow c then false
  else if perRow.contains n then true
  else if stable.contains n || ordered.contains n then false
  else approximate.contains n || "APPROX_".toList.isPrefixOf n.toList || "HLL_COUNT.".toList.isPrefixOf n.toList

def decides (c : Call) :=
  if !["ARRAY_AGG", "STRING_AGG", "ARRAY_CONCAT_AGG"].contains c.name || c.orderBy.isEmpty then false
  else match c.first with
    | none => false
    | some first => c.orderBy.contains first

def tieCall (c : Call) :=
  let n := base c.name
  !byWindow c && !perRow.contains n && !stable.contains n && ordered.contains n && !(decides c)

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

def queries (v : Evidence) := v.visits.filterMap fun
  | .inner q => some q
  | _ => none

def hasLimit (q : QueryVisit) := q.limit || q.pipes.contains .limit

def arraysOf (r : Report) := r.findings.filterMap fun
  | .array detail => some detail
  | _ => none

def windowsOf (r : Report) := r.findings.filterMap fun
  | .window detail => some detail
  | _ => none

def trace (v : Evidence) : Trace where
  calls := v.visits.filterMap fun | .call c => some c | _ => none
  samples := (v.visits.filterMap fun
      | .sampleTable => some Sample.table
      | .sampleDerived => some Sample.derived
      | _ => none) ++
    ((v.root :: queries v).flatMap fun q =>
      q.pipes.filterMap fun | .sample => some Sample.pipe | _ => none)
  expansion := v.visits.any fun | .unnest => true | _ => false
  constructed := v.visits.any fun | .arraySubquery => true | _ => false
  innerLimits := ((queries v).filter hasLimit).length
  limit := v.root.limit
  ordered := v.ordered
  unsupported := v.report.unsupported.isSome
  arrayTie := !(arraysOf v.report).isEmpty
  limitTie := v.report.findings.contains .limit
  windowUnsupported := v.keyed.unsupported.isSome
  windowTie := !(windowsOf v.keyed).isEmpty

def stableCall (c : Call) :=
  let n := base c.name
  !byWindow c && !perRow.contains n && stable.contains n

def routineCall (c : Call) :=
  let n := base c.name
  !byWindow c && !hardCall c && !stable.contains n && !ordered.contains n &&
    !aggregates.contains n && !builtins.contains n

def sharedTime := "CURRENT_DATE/CURRENT_TIMESTAMP-style calls return the same value in both queries (evaluated at the same time)"

def sites (v : Evidence) :=
  let e := trace v
  ((e.calls.filter tieCall).map fun c => "order-dependent aggregate " ++ c.text) ++
  (if (e.expansion && e.constructed) then (arraysOf v.report).map fun d => "tie-dependent array order: " ++ d else []) ++
  (if (e.innerLimits > 0) && !e.unsupported && e.limitTie then
     ["LIMIT inside a subquery can select different rows on each run"] else []) ++
  (if (e.calls.any byWindow) then (windowsOf v.keyed).map fun d => "tie-dependent window: " ++ d else [])

def tieLabel (t : String) := PremiseRegistry.SAME_TIE_BREAKING_ASSUMPTION ++ ": " ++ t

def assumptions (v : Evidence) (same : Bool) :=
  let e := trace v
  (if (e.expansion && e.constructed) then v.report.facts else []) ++
  (if (e.calls.any stableCall) then [sharedTime] else []) ++
  (if (e.calls.any routineCall) then [PremiseRegistry.ROUTINE_ASSUMPTION] else []) ++
  (if (e.innerLimits > 0) && !e.unsupported && !e.limitTie then v.report.facts else []) ++
  (if (e.calls.any byWindow) then v.keyed.facts else []) ++
  (if same then (sites v).map tieLabel else [])

end VolatilityGate
