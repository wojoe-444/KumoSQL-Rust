/- Generated with --kernel crates/kumosql-prover/src/gate_kernel.rs. Do not edit: change the Rust and regenerate. -/
import KernelPrelude

set_option linter.unusedVariables false

inductive GateKernel.Volatility where
  | Deterministic : GateKernel.Volatility
  | StablePerQuery : GateKernel.Volatility
  | PerRow : GateKernel.Volatility
  | OrderDependent : GateKernel.Volatility
  | Approximate : GateKernel.Volatility
  | Routine : GateKernel.Volatility
deriving DecidableEq

inductive GateKernel.Over where
  | Plain : GateKernel.Over
  | Spec : Bool → GateKernel.Over
  | Named : GateKernel.Over
deriving DecidableEq

structure GateKernel.Call where
  name : String
  text : String
  over : GateKernel.Over
  order_decides : Bool
deriving DecidableEq

inductive GateKernel.Site where
  | Call : GateKernel.Call → GateKernel.Site
  | System : String → GateKernel.Site
  | Sample : GateKernel.Site
deriving DecidableEq

inductive GateKernel.Kind where
  | PerRow : GateKernel.Kind
  | Stable : GateKernel.Kind
  | OrderDependent : GateKernel.Kind
  | Approximate : GateKernel.Kind
  | Positional : GateKernel.Kind
  | RowFrame : GateKernel.Kind
  | Routine : GateKernel.Kind
  | System : GateKernel.Kind
  | Sample : GateKernel.Kind
  | Clear : GateKernel.Kind
deriving DecidableEq

structure GateKernel.Found where
  kind : GateKernel.Kind
  text : String
deriving DecidableEq

mutual
inductive GateKernel.Note where
  | Volatile : String → GateKernel.Note
  | Approximate : String → GateKernel.Note
  | Sampling : GateKernel.Note
  | System : String → GateKernel.Note
  | OrderDependent : String → GateKernel.Note
  | ArrayUnchecked : GateKernel.Note
  | TiedArray : String → GateKernel.Note
  | InnerLimit : GateKernel.Note
  | TiedWindow : String → GateKernel.Note
  | WindowsUnread : GateKernel.Note
  | LimitWithoutOrder : GateKernel.Note
  | Judged : String → GateKernel.Note
  | StableQuery : GateKernel.Note
  | Routine : GateKernel.Note
  | SameTies : GateKernel.Note → GateKernel.Note
  | ExecuteImmediate : GateKernel.Note
  | Unmodeled : GateKernel.Note
  | NestedRoutine : GateKernel.Note
  | TableFunction : String → GateKernel.Note
  | StableStatement : GateKernel.Note
  | OrderedLimit : GateKernel.Note
  | PipeLimit : GateKernel.Note
  | RowOrder : GateKernel.Note
  | DefaultsPremise : GateKernel.Note
  | DefaultUnreadable : String → GateKernel.Note
  | DefaultReadsRows : String → GateKernel.Note
  | InDefault : String → GateKernel.Note → GateKernel.Note
  | ViewsPremise : GateKernel.Note
  | ViewCycle : String → GateKernel.Note
  | ViewUnreadable : String → GateKernel.Note
  | InView : String → GateKernel.Note → GateKernel.Note
end

deriving instance DecidableEq for GateKernel.Note

structure GateKernel.Verdict where
  blocking : (List GateKernel.Note)
  assumptions : (List GateKernel.Note)
deriving DecidableEq

inductive GateKernel.TieKind where
  | Window : GateKernel.TieKind
  | Limit : GateKernel.TieKind
  | Array : GateKernel.TieKind
  | Other : GateKernel.TieKind
deriving DecidableEq

structure GateKernel.TieFinding where
  kind : GateKernel.TieKind
  detail : String
deriving DecidableEq

structure GateKernel.TieReport where
  unsupported : Bool
  findings : (List GateKernel.TieFinding)
  judged : (List String)
deriving DecidableEq

structure GateKernel.QueryFacts where
  sites : (List GateKernel.Site)
  arrays : (Option GateKernel.TieReport)
  inner_limits : (Option GateKernel.TieReport)
  windows : (Option GateKernel.TieReport)
  limit_without_order : Bool
deriving DecidableEq

inductive GateKernel.StatementKind where
  | ExecuteImmediate : GateKernel.StatementKind
  | Unmodeled : GateKernel.StatementKind
  | Call : GateKernel.StatementKind
  | CreateFunction : GateKernel.StatementKind
  | NestedRoutine : GateKernel.StatementKind
  | Other : GateKernel.StatementKind
deriving DecidableEq

structure GateKernel.TopLimit where
  ordered : (Option GateKernel.TieReport)
  pipe : Bool
deriving DecidableEq

structure GateKernel.RowOrder where
  report : GateKernel.TieReport
  pipe : Bool
deriving DecidableEq

structure GateKernel.StatementQuery where
  facts : GateKernel.QueryFacts
  top : GateKernel.TopLimit
deriving DecidableEq

structure GateKernel.DeclaredDefault where
  column : String
  reads : Bool
  sites : (List GateKernel.Site)
deriving DecidableEq

inductive GateKernel.DefaultUse where
  | Undeclared : GateKernel.DefaultUse
  | Unreadable : String → GateKernel.DefaultUse
  | Declared : GateKernel.DeclaredDefault → GateKernel.DefaultUse
deriving DecidableEq

mutual
inductive GateKernel.ViewRead where
  | Table : GateKernel.ViewRead
  | Unrecorded : GateKernel.ViewRead
  | Cycle : String → GateKernel.ViewRead
  | Unreadable : String → GateKernel.ViewRead
  | Body : String → GateKernel.Gate → GateKernel.ViewRead
inductive GateKernel.Gate where
  | mk (kind : GateKernel.StatementKind) (outside : (List GateKernel.Site)) (table_functions : (List String)) (queries : (List GateKernel.StatementQuery)) (defaults : (List GateKernel.DefaultUse)) (views : (List GateKernel.ViewRead)) (orders : (List GateKernel.RowOrder)) (runs : (List GateKernel.Gate)) : GateKernel.Gate
end

-- No Lean equality for ViewRead, Gate: Lean cannot derive it for mutual inductives, so `==` on them does not elaborate.

def GateKernel.Gate.kind : GateKernel.Gate → GateKernel.StatementKind
  | GateKernel.Gate.mk x _ _ _ _ _ _ _ => x

def GateKernel.Gate.outside : GateKernel.Gate → (List GateKernel.Site)
  | GateKernel.Gate.mk _ x _ _ _ _ _ _ => x

def GateKernel.Gate.table_functions : GateKernel.Gate → (List String)
  | GateKernel.Gate.mk _ _ x _ _ _ _ _ => x

def GateKernel.Gate.queries : GateKernel.Gate → (List GateKernel.StatementQuery)
  | GateKernel.Gate.mk _ _ _ x _ _ _ _ => x

def GateKernel.Gate.defaults : GateKernel.Gate → (List GateKernel.DefaultUse)
  | GateKernel.Gate.mk _ _ _ _ x _ _ _ => x

def GateKernel.Gate.views : GateKernel.Gate → (List GateKernel.ViewRead)
  | GateKernel.Gate.mk _ _ _ _ _ x _ _ => x

def GateKernel.Gate.orders : GateKernel.Gate → (List GateKernel.RowOrder)
  | GateKernel.Gate.mk _ _ _ _ _ _ x _ => x

def GateKernel.Gate.runs : GateKernel.Gate → (List GateKernel.Gate)
  | GateKernel.Gate.mk _ _ _ _ _ _ _ x => x

structure GateKernel.Header where
  tops : (List GateKernel.TopLimit)
  defaults : (List GateKernel.DefaultUse)
  views : (List GateKernel.ViewRead)

def GateKernel.per_row : (List String) :=
  ["RAND", "GENERATE_UUID", "NEWID", "UUID", "KEYS.NEW_KEYSET", "KEYS.NEW_WRAPPED_KEYSET", "KEYS.ROTATE_KEYSET", "KEYS.ROTATE_WRAPPED_KEYSET", "AEAD.ENCRYPT", "KEYS.REWRAP_KEYSET", "AI.GENERATE", "AI.GENERATE_BOOL", "AI.GENERATE_DOUBLE", "AI.GENERATE_INT", "AI.IF", "AI.SCORE", "AI.CLASSIFY", "AI.EMBED", "AI.SIMILARITY"]

def GateKernel.stable : (List String) :=
  ["CURRENT_DATE", "CURRENT_DATETIME", "CURRENT_TIME", "CURRENT_TIMESTAMP", "SESSION_USER", "CURRENT_USER"]

def GateKernel.order_dependent : (List String) :=
  ["ANY_VALUE", "ARRAY_AGG", "STRING_AGG", "ARRAY_CONCAT_AGG", "MAX_BY", "MIN_BY"]

def GateKernel.approximate : (List String) :=
  ["APPROX_COUNT_DISTINCT", "APPROX_QUANTILES", "APPROX_TOP_COUNT", "APPROX_TOP_SUM", "HLL_COUNT.MERGE", "HLL_COUNT.EXTRACT", "HLL_COUNT.INIT", "HLL_COUNT.MERGE_PARTIAL"]

def GateKernel.positional_windows : (List String) :=
  ["ROW_NUMBER", "NTILE", "LAG", "LEAD", "FIRST_VALUE", "LAST_VALUE", "NTH_VALUE", "ANY_VALUE"]

def GateKernel.aggregates : (List String) :=
  ["COUNT", "SUM", "MIN", "MAX", "AVG", "COUNTIF", "LOGICAL_AND", "LOGICAL_OR", "BIT_AND", "BIT_OR", "BIT_XOR", "ANY_VALUE", "ARRAY_AGG", "STRING_AGG", "ARRAY_CONCAT_AGG", "MAX_BY", "MIN_BY", "STDDEV", "STDDEV_POP", "STDDEV_SAMP", "VARIANCE", "VAR_POP", "VAR_SAMP", "CORR", "COVAR_POP", "COVAR_SAMP", "APPROX_COUNT_DISTINCT", "APPROX_QUANTILES", "APPROX_TOP_COUNT", "APPROX_TOP_SUM", "GROUPING"]

def GateKernel.deterministic_builtins : (List String) :=
  ["ABS", "ACOS", "ASIN", "ATAN", "ATAN2", "CEIL", "CEILING", "COS", "COSH", "DIV", "EXP", "FLOOR", "GREATEST", "LEAST", "LN", "LOG", "LOG10", "MOD", "POW", "POWER", "ROUND", "SAFE_DIVIDE", "SAFE_MULTIPLY", "SAFE_ADD", "SAFE_SUBTRACT", "SAFE_NEGATE", "SIGN", "SIN", "SINH", "SQRT", "TAN", "TANH", "TRUNC", "IEEE_DIVIDE", "IS_INF", "IS_NAN", "COALESCE", "IFNULL", "IF", "NULLIF", "NULLIFZERO", "ZEROIFNULL", "CONCAT", "LENGTH", "CHAR_LENGTH", "CHARACTER_LENGTH", "BYTE_LENGTH", "LOWER", "UPPER", "LTRIM", "RTRIM", "TRIM", "LPAD", "RPAD", "REPLACE", "REPEAT", "REVERSE", "SUBSTR", "SUBSTRING", "STRPOS", "STARTS_WITH", "ENDS_WITH", "CONTAINS_SUBSTR", "INSTR", "LEFT", "RIGHT", "SPLIT", "REGEXP_CONTAINS", "REGEXP_EXTRACT", "REGEXP_EXTRACT_ALL", "REGEXP_REPLACE", "REGEXP_INSTR", "FORMAT", "INITCAP", "ASCII", "CHR", "CODE_POINTS_TO_STRING", "TO_CODE_POINTS", "TO_BASE64", "FROM_BASE64", "TO_HEX", "FROM_HEX", "MD5", "SHA1", "SHA256", "SHA512", "FARM_FINGERPRINT", "NORMALIZE", "NORMALIZE_AND_CASEFOLD", "SOUNDEX", "TRANSLATE", "UNICODE", "COLLATE", "DATE", "DATETIME", "TIME", "TIMESTAMP", "DATE_ADD", "DATE_SUB", "DATE_DIFF", "DATE_TRUNC", "DATETIME_ADD", "DATETIME_SUB", "DATETIME_DIFF", "DATETIME_TRUNC", "TIMESTAMP_ADD", "TIMESTAMP_SUB", "TIMESTAMP_DIFF", "TIMESTAMP_TRUNC", "TIME_ADD", "TIME_SUB", "TIME_DIFF", "TIME_TRUNC", "FORMAT_DATE", "FORMAT_DATETIME", "FORMAT_TIMESTAMP", "FORMAT_TIME", "PARSE_DATE", "PARSE_DATETIME", "PARSE_TIMESTAMP", "PARSE_TIME", "UNIX_DATE", "UNIX_SECONDS", "UNIX_MILLIS", "UNIX_MICROS", "DATE_FROM_UNIX_DATE", "TIMESTAMP_SECONDS", "TIMESTAMP_MILLIS", "TIMESTAMP_MICROS", "LAST_DAY", "EXTRACT", "GENERATE_ARRAY", "GENERATE_DATE_ARRAY", "GENERATE_TIMESTAMP_ARRAY", "ARRAY_LENGTH", "ARRAY_TO_STRING", "ARRAY_REVERSE", "ARRAY_CONCAT", "ARRAY_FIRST", "ARRAY_LAST", "ARRAY_SLICE", "ARRAY_INCLUDES", "OFFSET", "ORDINAL", "SAFE_OFFSET", "SAFE_ORDINAL", "TO_JSON", "TO_JSON_STRING", "JSON_EXTRACT", "JSON_EXTRACT_SCALAR", "JSON_QUERY", "JSON_VALUE", "JSON_EXTRACT_ARRAY", "JSON_QUERY_ARRAY", "JSON_VALUE_ARRAY", "PARSE_JSON", "JSON_TYPE", "INT64", "FLOAT64", "BOOL", "STRING", "LAX_INT64", "LAX_FLOAT64", "LAX_BOOL", "LAX_STRING", "ST_GEOGPOINT", "ST_DISTANCE", "ST_CONTAINS", "ST_INTERSECTS", "ST_ASTEXT", "ST_GEOGFROMTEXT", "NET.HOST", "NET.REG_DOMAIN", "NET.PUBLIC_SUFFIX", "BIT_COUNT", "RANGE", "RANGE_START", "RANGE_END", "STRUCT", "ARRAY", "CAST", "SAFE_CAST", "FORMAT_NUMBER", "DATE_BUCKET", "DATETIME_BUCKET", "TIMESTAMP_BUCKET", "JUSTIFY_DAYS", "JUSTIFY_HOURS", "JUSTIFY_INTERVAL", "MAKE_INTERVAL", "ROW_NUMBER", "RANK", "DENSE_RANK", "PERCENT_RANK", "CUME_DIST", "NTILE", "LAG", "LEAD", "FIRST_VALUE", "LAST_VALUE", "NTH_VALUE", "PERCENTILE_CONT", "PERCENTILE_DISC", "EDIT_DISTANCE", "ERROR"]

def GateKernel.base_name (upper : String) : String :=
  Rust.unwrap_or (Rust.strip_prefix upper "SAFE.") upper

def GateKernel.classify (upper : String) : GateKernel.Volatility :=
  let name := GateKernel.base_name upper;
  if Rust.contains (GateKernel.per_row) name then
    GateKernel.Volatility.PerRow
  else
    if Rust.contains (GateKernel.stable) name then
      GateKernel.Volatility.StablePerQuery
    else
      if Rust.contains (GateKernel.order_dependent) name then
        GateKernel.Volatility.OrderDependent
      else
        if (((Rust.contains (GateKernel.approximate) name) || (Rust.starts_with name "APPROX_")) || (Rust.starts_with name "HLL_COUNT.")) then
          GateKernel.Volatility.Approximate
        else
          if ((Rust.contains (GateKernel.aggregates) name) || (Rust.contains (GateKernel.deterministic_builtins) name)) then
            GateKernel.Volatility.Deterministic
          else
            GateKernel.Volatility.Routine

def GateKernel.call_kind (call : GateKernel.Call) : GateKernel.Kind :=
  let base := GateKernel.base_name call.name;
  let windowed := (match call.over with
     | GateKernel.Over.Plain =>
         none
     | GateKernel.Over.Named =>
         some GateKernel.Kind.Positional
     | GateKernel.Over.Spec rows_ordered =>
         if Rust.contains (GateKernel.positional_windows) base then
           some GateKernel.Kind.Positional
         else
           if rows_ordered then
             some GateKernel.Kind.RowFrame
           else
             none);
  (match windowed with
   | some kind =>
       kind
   | none =>
       (match (GateKernel.classify call.name) with
        | GateKernel.Volatility.PerRow =>
            GateKernel.Kind.PerRow
        | GateKernel.Volatility.StablePerQuery =>
            GateKernel.Kind.Stable
        | GateKernel.Volatility.OrderDependent =>
            if call.order_decides then
              GateKernel.Kind.Clear
            else
              GateKernel.Kind.OrderDependent
        | GateKernel.Volatility.Approximate =>
            GateKernel.Kind.Approximate
        | GateKernel.Volatility.Routine =>
            GateKernel.Kind.Routine
        | GateKernel.Volatility.Deterministic =>
            GateKernel.Kind.Clear))

def GateKernel.classify_site (site : GateKernel.Site) : GateKernel.Found :=
  match site with
  | GateKernel.Site.Call call =>
      let kind := GateKernel.call_kind call;
      if (kind == GateKernel.Kind.Routine) then
        GateKernel.Found.mk kind (Rust.clone call.name)
      else
        GateKernel.Found.mk kind (Rust.clone call.text)
  | GateKernel.Site.System name =>
      GateKernel.Found.mk GateKernel.Kind.System (Rust.clone name)
  | GateKernel.Site.Sample =>
      GateKernel.Found.mk GateKernel.Kind.Sample ""

def GateKernel.scan (sites : (List GateKernel.Site)) : (List GateKernel.Found) :=
  Rust.collect (Rust.map (Rust.iter sites) GateKernel.classify_site)

def GateKernel.texts (found : (List GateKernel.Found)) (kind : GateKernel.Kind) : (List String) :=
  Rust.collect (Rust.map (Rust.filter (Rust.iter found) (fun f =>
             (f.kind == kind))) (fun f =>
          Rust.clone f.text))

def GateKernel.has (found : (List GateKernel.Found)) (kind : GateKernel.Kind) : Bool :=
  Rust.any (Rust.iter found) (fun f =>
       (f.kind == kind))

def GateKernel.when (condition : Bool) (note : GateKernel.Note) : (List GateKernel.Note) :=
  if condition then
    [note]
  else
    []

def GateKernel.empty : GateKernel.Verdict :=
  GateKernel.Verdict.mk [] []

def GateKernel.blocks (note : GateKernel.Note) : GateKernel.Verdict :=
  GateKernel.Verdict.mk [note] []

def GateKernel.assumes (notes : (List GateKernel.Note)) : GateKernel.Verdict :=
  GateKernel.Verdict.mk [] notes

def GateKernel.join (a : GateKernel.Verdict) (b : GateKernel.Verdict) : GateKernel.Verdict :=
  GateKernel.Verdict.mk (Rust.concat [(Rust.clone a.blocking), (Rust.clone b.blocking)]) (Rust.concat [(Rust.clone a.assumptions), (Rust.clone b.assumptions)])

def GateKernel.joined (verdicts : (List GateKernel.Verdict)) : GateKernel.Verdict :=
  GateKernel.Verdict.mk (Rust.collect (Rust.flat_map (Rust.iter verdicts) (fun v =>
             Rust.clone v.blocking))) (Rust.collect (Rust.flat_map (Rust.iter verdicts) (fun v =>
             Rust.clone v.assumptions)))

def GateKernel.same_ties (ties : (List GateKernel.Note)) : (List GateKernel.Note) :=
  Rust.collect (Rust.map (Rust.iter ties) (fun t =>
          GateKernel.Note.SameTies (Rust.clone t)))

def GateKernel.settle (blocking : (List GateKernel.Note)) (ties : (List GateKernel.Note)) (assumptions : (List GateKernel.Note)) (same_tie_breaking : Bool) : GateKernel.Verdict :=
  if same_tie_breaking then
    GateKernel.Verdict.mk blocking (Rust.concat [assumptions, (GateKernel.same_ties ties)])
  else
    GateKernel.Verdict.mk (Rust.concat [blocking, ties]) assumptions

def GateKernel.volatile_notes (found : (List GateKernel.Found)) : (List GateKernel.Note) :=
  Rust.collect (Rust.map (Rust.iter (GateKernel.texts found GateKernel.Kind.PerRow)) (fun s =>
          GateKernel.Note.Volatile (Rust.clone s)))

def GateKernel.approximate_notes (found : (List GateKernel.Found)) : (List GateKernel.Note) :=
  Rust.collect (Rust.map (Rust.iter (GateKernel.texts found GateKernel.Kind.Approximate)) (fun s =>
          GateKernel.Note.Approximate (Rust.clone s)))

def GateKernel.system_notes (found : (List GateKernel.Found)) : (List GateKernel.Note) :=
  Rust.collect (Rust.map (Rust.iter (GateKernel.texts found GateKernel.Kind.System)) (fun s =>
          GateKernel.Note.System (Rust.clone s)))

def GateKernel.hard (found : (List GateKernel.Found)) : (List GateKernel.Note) :=
  Rust.concat [(GateKernel.volatile_notes found), (GateKernel.approximate_notes found), (GateKernel.when (GateKernel.has found GateKernel.Kind.Sample) GateKernel.Note.Sampling), (GateKernel.system_notes found)]

def GateKernel.tie_notes (found : (List GateKernel.Found)) : (List GateKernel.Note) :=
  Rust.collect (Rust.map (Rust.iter (GateKernel.texts found GateKernel.Kind.OrderDependent)) (fun s =>
          GateKernel.Note.OrderDependent (Rust.clone s)))

def GateKernel.tied (report : GateKernel.TieReport) (kind : GateKernel.TieKind) : Bool :=
  Rust.any (Rust.iter report.findings) (fun f =>
       (f.kind == kind))

def GateKernel.details (report : GateKernel.TieReport) (kind : GateKernel.TieKind) : (List String) :=
  Rust.collect (Rust.map (Rust.filter (Rust.iter report.findings) (fun f =>
             (f.kind == kind))) (fun f =>
          Rust.clone f.detail))

def GateKernel.judged (report : GateKernel.TieReport) : (List GateKernel.Note) :=
  Rust.collect (Rust.map (Rust.iter report.judged) (fun j =>
          GateKernel.Note.Judged (Rust.clone j)))

def GateKernel.array_blocks (report : (Option GateKernel.TieReport)) : (List GateKernel.Note) :=
  match report with
  | some r =>
      GateKernel.when r.unsupported GateKernel.Note.ArrayUnchecked
  | none =>
      []

def GateKernel.array_ties (report : (Option GateKernel.TieReport)) : (List GateKernel.Note) :=
  match report with
  | some r =>
      Rust.collect (Rust.map (Rust.iter (GateKernel.details r GateKernel.TieKind.Array)) (fun d =>
              GateKernel.Note.TiedArray (Rust.clone d)))
  | none =>
      []

def GateKernel.array_judged (report : (Option GateKernel.TieReport)) : (List GateKernel.Note) :=
  match report with
  | some r =>
      GateKernel.judged r
  | none =>
      []

def GateKernel.inner_blocks (report : (Option GateKernel.TieReport)) : (List GateKernel.Note) :=
  match report with
  | some r =>
      GateKernel.when r.unsupported GateKernel.Note.InnerLimit
  | none =>
      []

def GateKernel.inner_ties (report : (Option GateKernel.TieReport)) : (List GateKernel.Note) :=
  match report with
  | some r =>
      GateKernel.when ((!r.unsupported) && (GateKernel.tied r GateKernel.TieKind.Limit)) GateKernel.Note.InnerLimit
  | none =>
      []

def GateKernel.inner_judged (report : (Option GateKernel.TieReport)) : (List GateKernel.Note) :=
  match report with
  | some r =>
      if (r.unsupported || (GateKernel.tied r GateKernel.TieKind.Limit)) then
        []
      else
        GateKernel.judged r
  | none =>
      []

def GateKernel.window_blocks (windowed : Bool) (report : (Option GateKernel.TieReport)) : (List GateKernel.Note) :=
  if !windowed then
    []
  else
    (match report with
     | some r =>
         GateKernel.when r.unsupported GateKernel.Note.WindowsUnread
     | none =>
         [GateKernel.Note.WindowsUnread])

def GateKernel.window_ties (windowed : Bool) (report : (Option GateKernel.TieReport)) : (List GateKernel.Note) :=
  match report with
  | some r =>
      if windowed then
        Rust.collect (Rust.map (Rust.iter (GateKernel.details r GateKernel.TieKind.Window)) (fun d =>
                GateKernel.Note.TiedWindow (Rust.clone d)))
      else
        []
  | none =>
      []

def GateKernel.window_judged (windowed : Bool) (report : (Option GateKernel.TieReport)) : (List GateKernel.Note) :=
  match report with
  | some r =>
      if windowed then
        GateKernel.judged r
      else
        []
  | none =>
      []

def GateKernel.query_gate (same_tie_breaking : Bool) (query : GateKernel.QueryFacts) : GateKernel.Verdict :=
  let found := GateKernel.scan query.sites;
  let windowed := ((GateKernel.has found GateKernel.Kind.Positional) || (GateKernel.has found GateKernel.Kind.RowFrame));
  let blocking := Rust.concat [(GateKernel.hard found), (GateKernel.array_blocks query.arrays), (GateKernel.inner_blocks query.inner_limits), (GateKernel.window_blocks windowed query.windows), (GateKernel.when query.limit_without_order GateKernel.Note.LimitWithoutOrder)];
  let ties := Rust.concat [(GateKernel.tie_notes found), (GateKernel.array_ties query.arrays), (GateKernel.inner_ties query.inner_limits), (GateKernel.window_ties windowed query.windows)];
  let assumptions := Rust.concat [(GateKernel.array_judged query.arrays), (GateKernel.when (GateKernel.has found GateKernel.Kind.Stable) GateKernel.Note.StableQuery), (GateKernel.when (GateKernel.has found GateKernel.Kind.Routine) GateKernel.Note.Routine), (GateKernel.inner_judged query.inner_limits), (GateKernel.window_judged windowed query.windows)];
  GateKernel.settle blocking ties assumptions same_tie_breaking

def GateKernel.kind_blocks (kind : GateKernel.StatementKind) : (List GateKernel.Note) :=
  match kind with
  | GateKernel.StatementKind.ExecuteImmediate =>
      [GateKernel.Note.ExecuteImmediate]
  | GateKernel.StatementKind.Unmodeled =>
      [GateKernel.Note.Unmodeled]
  | GateKernel.StatementKind.NestedRoutine =>
      [GateKernel.Note.NestedRoutine]
  | GateKernel.StatementKind.Call | GateKernel.StatementKind.CreateFunction | GateKernel.StatementKind.Other =>
      []

def GateKernel.top_limit (top : GateKernel.TopLimit) (same_tie_breaking : Bool) : GateKernel.Verdict :=
  let ordered := (match top.ordered with
     | none =>
         GateKernel.empty
     | some r =>
         if r.unsupported then
           GateKernel.blocks GateKernel.Note.OrderedLimit
         else
           if !(GateKernel.tied r GateKernel.TieKind.Limit) then
             GateKernel.assumes (GateKernel.judged r)
           else
             if same_tie_breaking then
               GateKernel.assumes [(GateKernel.Note.SameTies GateKernel.Note.OrderedLimit)]
             else
               GateKernel.blocks GateKernel.Note.OrderedLimit);
  let pipe := if top.pipe then
      GateKernel.blocks GateKernel.Note.PipeLimit
    else
      GateKernel.empty;
  GateKernel.join ordered pipe

def GateKernel.tops_verdict (tops : (List GateKernel.TopLimit)) (same_tie_breaking : Bool) : GateKernel.Verdict :=
  GateKernel.joined (Rust.collect (Rust.map (Rust.iter tops) (fun t =>
             GateKernel.top_limit t same_tie_breaking)))

def GateKernel.row_order (order : GateKernel.RowOrder) (same_tie_breaking : Bool) : GateKernel.Verdict :=
  if (order.report.unsupported || order.pipe) then
    GateKernel.blocks GateKernel.Note.RowOrder
  else
    if !(GateKernel.tied order.report GateKernel.TieKind.Array) then
      GateKernel.assumes (GateKernel.judged order.report)
    else
      if same_tie_breaking then
        GateKernel.assumes [(GateKernel.Note.SameTies GateKernel.Note.RowOrder)]
      else
        GateKernel.blocks GateKernel.Note.RowOrder

def GateKernel.statement_query (query : GateKernel.StatementQuery) (same_tie_breaking : Bool) : GateKernel.Verdict :=
  GateKernel.join (GateKernel.query_gate same_tie_breaking query.facts) (GateKernel.top_limit query.top same_tie_breaking)

def GateKernel.in_default (column : String) (notes : (List GateKernel.Note)) : (List GateKernel.Note) :=
  Rust.collect (Rust.map (Rust.iter notes) (fun n =>
          GateKernel.Note.InDefault (Rust.to_string column) (Rust.clone n)))

def GateKernel.judge_default (default : GateKernel.DeclaredDefault) (same_tie_breaking : Bool) : GateKernel.Verdict :=
  let found := GateKernel.scan default.sites;
  let reads := ((default.reads || (GateKernel.has found GateKernel.Kind.Positional)) || (GateKernel.has found GateKernel.Kind.RowFrame));
  let ties := GateKernel.in_default default.column (GateKernel.tie_notes found);
  let blocking := Rust.concat [(GateKernel.when reads (GateKernel.Note.DefaultReadsRows (Rust.clone default.column))), (GateKernel.in_default default.column (GateKernel.hard found))];
  let assumptions := Rust.concat [(GateKernel.when (GateKernel.has found GateKernel.Kind.Stable) GateKernel.Note.StableStatement), (GateKernel.when (GateKernel.has found GateKernel.Kind.Routine) GateKernel.Note.Routine)];
  if same_tie_breaking then
    GateKernel.Verdict.mk blocking (Rust.concat [(GateKernel.same_ties ties), assumptions])
  else
    GateKernel.Verdict.mk (Rust.concat [blocking, ties]) assumptions

def GateKernel.default_use (used : GateKernel.DefaultUse) (same_tie_breaking : Bool) : GateKernel.Verdict :=
  match used with
  | GateKernel.DefaultUse.Undeclared =>
      GateKernel.assumes [GateKernel.Note.DefaultsPremise]
  | GateKernel.DefaultUse.Unreadable column =>
      GateKernel.blocks (GateKernel.Note.DefaultUnreadable (Rust.clone column))
  | GateKernel.DefaultUse.Declared default =>
      GateKernel.judge_default default same_tie_breaking

def GateKernel.defaults_verdict (defaults : (List GateKernel.DefaultUse)) (same_tie_breaking : Bool) : GateKernel.Verdict :=
  GateKernel.joined (Rust.collect (Rust.map (Rust.iter defaults) (fun d =>
             GateKernel.default_use d same_tie_breaking)))

def GateKernel.in_view (name : String) (notes : (List GateKernel.Note)) : (List GateKernel.Note) :=
  Rust.collect (Rust.map (Rust.iter notes) (fun n =>
          GateKernel.Note.InView (Rust.to_string name) (Rust.clone n)))

def GateKernel.orders_verdict (orders : (List GateKernel.RowOrder)) (same_tie_breaking : Bool) : GateKernel.Verdict :=
  GateKernel.joined (Rust.collect (Rust.map (Rust.iter orders) (fun o =>
             GateKernel.row_order o same_tie_breaking)))

def GateKernel.queries_verdict (queries : (List GateKernel.StatementQuery)) (same_tie_breaking : Bool) : GateKernel.Verdict :=
  GateKernel.joined (Rust.collect (Rust.map (Rust.iter queries) (fun q =>
             GateKernel.statement_query q same_tie_breaking)))

mutual
def GateKernel.view_read (same_tie_breaking : Bool) (read : GateKernel.ViewRead) : GateKernel.Verdict :=
  match read with
  | GateKernel.ViewRead.Table =>
      GateKernel.empty
  | GateKernel.ViewRead.Unrecorded =>
      GateKernel.assumes [GateKernel.Note.ViewsPremise]
  | GateKernel.ViewRead.Cycle name =>
      GateKernel.blocks (GateKernel.Note.ViewCycle (Rust.clone name))
  | GateKernel.ViewRead.Unreadable name =>
      GateKernel.blocks (GateKernel.Note.ViewUnreadable (Rust.clone name))
  | GateKernel.ViewRead.Body name body =>
      let inner := GateKernel.gate same_tie_breaking body;
      GateKernel.Verdict.mk (GateKernel.in_view name inner.blocking) inner.assumptions
termination_by structural read

def GateKernel.views_verdict (same_tie_breaking : Bool) (reads : (List GateKernel.ViewRead)) : GateKernel.Verdict :=
  match reads with
  | [] =>
      GateKernel.empty
  | read :: rest =>
      GateKernel.join (GateKernel.view_read same_tie_breaking read) (GateKernel.views_verdict same_tie_breaking rest)
termination_by structural reads

def GateKernel.runs_verdict (same_tie_breaking : Bool) (runs : (List GateKernel.Gate)) : GateKernel.Verdict :=
  match runs with
  | [] =>
      GateKernel.empty
  | run :: rest =>
      GateKernel.join (GateKernel.gate same_tie_breaking run) (GateKernel.runs_verdict same_tie_breaking rest)
termination_by structural runs

def GateKernel.gate (same_tie_breaking : Bool) (statement : GateKernel.Gate) : GateKernel.Verdict :=
  match statement with
  | GateKernel.Gate.mk kind outside table_functions queries defaults views orders runs =>
      let found := GateKernel.scan outside;
      let ties := GateKernel.tie_notes found;
      let functions := Rust.collect (Rust.map (Rust.iter table_functions) (fun f =>
                GateKernel.Note.TableFunction (Rust.clone f)));
      let own := GateKernel.Verdict.mk (Rust.concat [(GateKernel.kind_blocks kind), functions, (GateKernel.hard found), (if same_tie_breaking then
                 []
               else
                 Rust.clone ties)]) (Rust.concat [(GateKernel.when (kind == GateKernel.StatementKind.Call) GateKernel.Note.Routine), (if same_tie_breaking then
                 GateKernel.same_ties ties
               else
                 []), (GateKernel.when (GateKernel.has found GateKernel.Kind.Stable) GateKernel.Note.StableStatement), (GateKernel.when (GateKernel.has found GateKernel.Kind.Routine) GateKernel.Note.Routine)]);
      let parts := [own, (GateKernel.queries_verdict queries same_tie_breaking), (GateKernel.defaults_verdict defaults same_tie_breaking), (GateKernel.views_verdict same_tie_breaking views), (GateKernel.orders_verdict orders same_tie_breaking), (GateKernel.runs_verdict same_tie_breaking runs)];
      GateKernel.joined parts
termination_by structural statement

end

def GateKernel.header_gate (same_tie_breaking : Bool) (header : GateKernel.Header) : GateKernel.Verdict :=
  let parts := [(GateKernel.tops_verdict header.tops same_tie_breaking), (GateKernel.defaults_verdict header.defaults same_tie_breaking), (GateKernel.views_verdict same_tie_breaking header.views)];
  GateKernel.joined parts

