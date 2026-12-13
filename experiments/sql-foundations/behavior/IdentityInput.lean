import RustVerdict
import RustSqlx
import RustRegistry

namespace DynamicIdentity

/-- Inputs to checked_forms with simplification off and no output keys.
    None for validation means rejection. A successful validation reports
    whether the proof is limited to structural comparison. -/
structure Side where
  validation : Option Bool
  blockers : List String
  assumptions : List String
  columns : Option (List String)

structure Options where
  exact : Bool
  names : Bool

end DynamicIdentity
