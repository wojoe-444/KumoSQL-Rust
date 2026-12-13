import RustBounded
import WarehouseProof

namespace Bounded

def value : Json → Option Nat
  | .uint n => some n
  | .str s => decimal (trim s)
  | _ => none

theorem count_eq (j : Option Json) : count j = j.bind value := by
  cases j with
  | none => rfl
  | some j => cases j <;> rfl

theorem success_iff (r : Reply) :
    failed r = false ↔ r.status < 400 ∧ field r.body "error" = none := by
  simp [failed]

def top (r : Reply) := field r.body "statistics"
def nested (r : Reply) := (top r).bind (field · "query")
def bytes (j : Option Json) :=
  (j.bind (field · "totalBytesProcessed")).bind value

/-- A usable top-level count wins, including zero. Only its absence
    or failure to parse allows a query-level fallback. -/
def Reported (r : Reply) (n : Nat) : Prop :=
  bytes (top r) = some n ∨ (bytes (top r) = none ∧ bytes (nested r) = some n)

theorem get_field (v : Option Json) (k : String) :
    field (v.getD (.obj [])) k = v.bind (field · k) := by
  cases v <;> rfl

theorem nested_field (r : Reply) (k : String) :
    field (query r) k = (nested r).bind (field · k) := by
  rw [query,stats,get_field,get_field]
  rfl

theorem estimate_iff (r : Reply) (n : Nat) :
    estimate r = some n ↔ Reported r n := by
  rw [estimate,count_eq,count_eq,nested_field,stats,get_field]
  change ((bytes (top r)).orElse (fun _ => bytes (nested r)) = some n) ↔ _
  unfold Reported
  cases bytes (top r) <;> simp

def Statement (r : Reply) (s : String) : Prop :=
  (nested r).bind (field · "statementType") = some (.str s) ∧ s ≠ ""

theorem kind_iff (r : Reply) (s : String) : kind r = some s ↔ Statement r s := by
  rw [kind,nested_field,Statement]
  cases (nested r).bind (field · "statementType") with
  | none => simp
  | some v => cases v <;> simp <;> grind

def SafeReply (r : Reply) (cap : Nat) : Prop :=
  r.status < 400 ∧ field r.body "error" = none ∧
  (∀ s, Statement r s → s = "SELECT") ∧ ∀ n, Reported r n → n ≤ cap

theorem permit_iff (r : Reply) (cap : Nat) :
    permitted r cap = true ↔ SafeReply r cap := by
  unfold permitted
  simp only [SafeReply,← kind_iff,← estimate_iff]
  cases kind r <;> cases estimate r <;> simp [success_iff,and_assoc]

def Ready (i : Input) : Prop :=
  WarehouseText.Allowed i.sql 20000 ∧ 0 < i.cap ∧ 0 < i.rows ∧
  i.label ≠ "" ∧ i.label.length ≤ 63 ∧
  (∀ c ∈ i.label.toList, c.isLower = true ∨ c.isDigit = true ∨ c = '_' ∨ c = '-') ∧
  trim i.project ≠ ""

theorem local_iff (i : Input) : localChecks i = true ↔ Ready i := by
  simp [localChecks,Ready,WarehouseText.default_iff,and_assoc,or_assoc,Nat.pos_iff_ne_zero]

#print axioms count_eq
#print axioms success_iff
#print axioms get_field
#print axioms nested_field
#print axioms estimate_iff
#print axioms kind_iff
#print axioms permit_iff
#print axioms local_iff

def dryPost (i : Input) : Post :=
  .jobs i.project i.sql (region i.location) true false

def queryPost (i : Input) : Post :=
  .queries i.project i.sql (region i.location) false i.cache
    (toString i.cap) (min (i.rows + 1) 10000) 30000 i.label

theorem plan_eq (i : Input) : plan i = dryPost i := rfl

theorem execute_eq (i : Input) : execute i = queryPost i := rfl

def Authorized (i : Input) (e : Env) : Prop :=
  Ready i ∧ e.firstToken = true ∧
  ∃ r, e.reply = some r ∧ SafeReply r i.cap ∧ e.secondToken = true

theorem starts_iff (i : Input) (e : Env) :
    (trace i e).head? = some (dryPost i) ↔ Ready i ∧ e.firstToken = true := by
  unfold trace
  rw [plan_eq]
  simp only [← local_iff]
  split <;> simp_all

theorem trace_shape (i : Input) (e : Env) :
    trace i e = [] ∨ trace i e = [dryPost i] ∨ trace i e = [dryPost i,queryPost i] := by
  unfold trace
  rw [plan_eq,execute_eq]
  split
  · cases e.reply with
    | none => simp
    | some r => dsimp only; split <;> simp
  · simp

/-- Both directions fix the SQL and project in both requests, the order,
    the nonlegacy modes, the exact billing cap and first page size. -/
theorem posts_iff (i : Input) (e : Env) :
    trace i e = [dryPost i,queryPost i] ↔ Authorized i e := by
  unfold trace Authorized
  rw [plan_eq,execute_eq]
  simp only [← local_iff]
  split
  · next h =>
      cases e.reply with
      | none => simp
      | some r =>
        dsimp only
        simp only [← permit_iff]
        split <;> simp_all
  · next h => simp at h ⊢; grind

theorem execution_iff (i : Input) (e : Env) (p q : String) (loc : Option String)
    (legacy cache : Bool) (billed : String) (page timeout : Nat) (label : String) :
    .queries p q loc legacy cache billed page timeout label ∈ trace i e ↔
      Authorized i e ∧ p = i.project ∧ q = i.sql ∧ loc = region i.location ∧
      legacy = false ∧ cache = i.cache ∧ billed = toString i.cap ∧
      page = min (i.rows + 1) 10000 ∧ timeout = 30000 ∧ label = i.label := by
  rw [← posts_iff]
  rcases trace_shape i e with h | h | h <;> simp [h,dryPost,queryPost]

theorem over_cap_refused {i : Input} {e : Env} {r : Reply} {n : Nat}
    (reply : e.reply = some r) (report : Reported r n) (over : i.cap < n) :
    (trace i e).length ≤ 1 := by
  rcases trace_shape i e with h | h | h
  · simp [h]
  · simp [h]
  · obtain ⟨_,_,_,eq,ok,_⟩ := (posts_iff i e).mp h
    cases reply.symm.trans eq
    exact False.elim (Nat.not_le.mpr over (ok.2.2.2 n report))

/-- Absence of both fields is permitted by this local policy. -/
theorem missing_fields (cap : Nat) : permitted ⟨200,.obj []⟩ cap = true := by
  rfl

#print axioms plan_eq
#print axioms execute_eq
#print axioms starts_iff
#print axioms trace_shape
#print axioms posts_iff
#print axioms execution_iff
#print axioms over_cap_refused
#print axioms missing_fields

/-- Taking the page cap makes usize saturation unobservable on every
    target whose largest representable row count is at least 10000. -/
theorem page_saturation (rows maximum : Nat) (size : 10000 ≤ maximum) :
    min (min (rows + 1) maximum) 10000 = min (rows + 1) 10000 := by
  omega

theorem wrong_type_refused {i : Input} {e : Env} {r : Reply} {s : String}
    (reply : e.reply = some r) (reported : Statement r s) (bad : s ≠ "SELECT") :
    (trace i e).length ≤ 1 := by
  rcases trace_shape i e with h | h | h
  · simp [h]
  · simp [h]
  · obtain ⟨_,_,_,eq,ok,_⟩ := (posts_iff i e).mp h
    cases reply.symm.trans eq
    exact False.elim (bad (ok.2.2.1 s reported))

/-- Compose a recorded execution with the raw lexer, including the
    treatment of semicolons inside discarded comments and literals. -/
theorem execution_suffix {i : Input} {e : Env} {before after : List WarehouseText.Part}
    (posted : queryPost i ∈ trace i e)
    (split : WarehouseText.Partition i.sql.toList (before ++ (some .symbol,[';']) :: after)) :
    ∀ t ∈ WarehouseText.tokens after, RustReadonly.symbol t ";" = true := by
  have ready := ((execution_iff i e ..).mp posted).1.1
  exact WarehouseText.suffix_only ((WarehouseText.default_iff _).mpr ready.1) split

#print axioms page_saturation
#print axioms wrong_type_refused
#print axioms execution_suffix
end Bounded
