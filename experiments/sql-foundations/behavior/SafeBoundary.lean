import ConditionalEval

/- Errors crossing SAFE function calls in kumosql-eval. The prefix
   functions operate on lists of byte codes. They require no upper bound
   on the nesting depth or restrictions on the caller's message. -/
namespace SafeBoundary
open ConditionalEval

abbrev Bytes := List Nat

def fresh : Bytes → Bytes
  | 0 :: rest => 0 :: 0 :: rest
  | text => text

def mark (text : Bytes) : Bytes := 0 :: 97 :: 114 :: 103 :: 0 :: text

def pop : Bytes → Option Bytes
  | 0 :: 97 :: 114 :: 103 :: 0 :: rest => some rest
  | _ => none

def clean : Bytes → Bytes
  | 0 :: 97 :: 114 :: 103 :: 0 :: rest => clean rest
  | 0 :: 0 :: rest => 0 :: rest
  | text => text

def protect : Nat → Bytes → Bytes
  | 0, text => fresh text
  | d+1, text => mark (protect d text)

theorem unmarked (text : Bytes) : pop (fresh text) = none := by
  rcases text with _ | ⟨(_ | _), _⟩ <;> rfl

theorem pop_mark (text : Bytes) : pop (mark text) = some text := rfl

theorem roundtrip (d : Nat) (text : Bytes) : clean (protect d text) = text := by
  induction d with
  | zero => rcases text with _ | ⟨(_ | _), _⟩ <;> rfl
  | succ d ih => exact ih

theorem unique {d e : Nat} {x y : Bytes} :
    protect d x = protect e y ↔ d = e ∧ x = y := by
  constructor
  · intro h
    have text : x = y := by rw [← roundtrip d x, h, roundtrip]
    refine ⟨?_, text⟩
    induction d generalizing e with
    | zero =>
      cases e with
      | zero => rfl
      | succ e =>
        have clash := congrArg pop h
        simp [protect, pop_mark, unmarked] at clash
    | succ d ih =>
      cases e with
      | zero =>
        have clash := congrArg pop h
        simp [protect, pop_mark, unmarked] at clash
      | succ e =>
        have same := congrArg pop h
        simp only [protect, pop_mark, Option.some.injEq] at same
        exact congrArg Nat.succ (ih same)
  · rintro ⟨rfl, rfl⟩
    rfl

variable {α β : Type}

/-- An operation that would run if strict argument evaluation succeeds.
    All arguments are evaluated before a NULL can skip the operation.
    A failure stops the remaining work immediately. -/
def strict (seenNull : Bool) (body : Result β) : List (Result α) → Result β
  | [] => if seenNull then .null else body
  | .fail e :: _ => .fail e
  | .null :: xs => strict true body xs
  | .val _ :: xs => strict seenNull body xs

def firstFailure : List (Result α) → Option Failure
  | [] => none
  | .fail e :: _ => some e
  | _ :: xs => firstFailure xs

def isNull : Result α → Bool
  | .null => true
  | _ => false

theorem strict_iff (args : List (Result α)) (seen : Bool) (body : Result β) :
    strict seen body args =
      match firstFailure args with
      | some e => .fail e
      | none => if seen || args.any isNull then .null else body := by
  induction args generalizing seen with
  | nil => simp [strict, firstFailure]
  | cons x xs ih =>
    cases x <;> simp [strict, firstFailure, ih, isNull]

-- safe_wrap examines the returned error only. One guard around a
-- propagated argument error must be consumed, even inside another call.
def wrap (result : Result β) (msg : Bytes) : Result β × Bytes :=
  match result with
  | .fail .runtime =>
    match pop msg with
    | some rest => (.fail .runtime, rest)
    | none => (.null, [])
  | _ => (result, msg)

theorem argument (d : Nat) (text : Bytes) :
    wrap (.fail .runtime : Result β) (protect (d+1) text) =
      (.fail .runtime, protect d text) := rfl

theorem local_error (text : Bytes) :
    wrap (.fail .runtime : Result β) (fresh text) = (.null, []) := by
  simp [wrap, unmarked]

def safe (args : List (Result α)) (body : Result β) :=
  strict false (ifError body .null) args

-- A failing argument goes through guard. The body itself gets no guard.
def inside (seen : Bool) (body : Result β) (text : Bytes) :
    List (Result α) → Result β × Bytes
  | [] => (if seen then .null else body, fresh text)
  | .fail .runtime :: _ => (.fail .runtime, mark (fresh text))
  | .fail e :: _ => (.fail e, [])
  | .null :: xs => inside true body text xs
  | .val _ :: xs => inside seen body text xs

theorem wrapper_correct (args : List (Result α)) (seen : Bool)
    (body : Result β) (text : Bytes) :
    let p := inside seen body text args
    (wrap p.1 p.2).1 = strict seen (ifError body .null) args := by
  induction args generalizing seen with
  | nil =>
    cases seen <;> rcases body with _ | _ | (_ | _ | _) <;>
      simp [strict, inside, wrap, unmarked, ifError]
  | cons arg args ih =>
    rcases arg with _ | _ | (_ | _ | _)
    · exact ih seen
    · exact ih true
    all_goals rfl

theorem propagate {args : List (Result α)} {e : Failure}
    (h : firstFailure args = some e) (body : Result β) :
    safe args body = .fail e := by simp [safe, strict_iff, h]

theorem changed_iff (args : List (Result α)) (body : Result β) :
    safe args body ≠ strict false body args ↔
      firstFailure args = none ∧ args.any isNull = false ∧ body = .fail .runtime := by
  unfold safe
  simp only [strict_iff]
  cases firstFailure args <;> cases args.any isNull <;>
    rcases body with _ | _ | (_ | _ | _) <;> simp [ifError]

-- SAFE.SAFE_DIVIDE has one layer from the prefix and one from the
-- intrinsic. Repeated protection of the same arguments changes neither
-- their failures nor the effect of handling the body error once.
def unwind : Nat → Result β × Bytes → Result β × Bytes
  | 0, p => p
  | n+1, p => unwind n (wrap p.1 p.2)

theorem nested_argument (layers remaining : Nat) (text : Bytes) :
    unwind layers ((.fail .runtime : Result β), protect (remaining + layers) text) =
      (.fail .runtime, protect remaining text) := by
  induction layers with
  | zero => rfl
  | succ n ih => exact ih

theorem nested_body (layers : Nat) (text : Bytes) :
    unwind (layers + 1) ((.fail .runtime : Result β), fresh text) = (.null, []) := by
  have unchanged (n : Nat) : unwind n ((.null : Result β), []) = (.null, []) := by
    induction n with
    | zero => rfl
    | succ n ih => exact ih
  rw [unwind]
  simp only [local_error, unchanged]

theorem repeated (args : List (Result α)) (body : Result β) :
    safe args (safe args body) = safe args body := by
  unfold safe
  simp only [strict_iff]
  cases firstFailure args <;> cases args.any isNull <;>
    rcases body with _ | _ | (_ | _ | _) <;> rfl

def castValue (convert : α → Result β) : Result α → Result β
  | .val x => ifError (convert x) .null
  | .null => .null
  | .fail e => .fail e

theorem cast_boundary (convert : α → Result β) (x : Result α) (fallback : Result β) :
    castValue convert x =
      safe [x] (match x with | .val v => convert v | _ => fallback) := by
  cases x <;> rfl

-- Rust replay uses synthetic BOOLs or the integers zero and one.
def inspect (depth : Nat) (msg : Bytes) :=
  let raw := protect depth msg
  (raw, clean raw, pop raw)

abbrev Input := Result Bool

def division (x y : Input) : Input :=
  match y with
  | .val false => .fail .runtime
  | _ => x

def binary (x y : Input) : List Nat :=
  let body := division x y
  let plain := strict false body [x,y]
  let quotient := safe [x,y] body
  let modulo := safe [x,y] (division (.val false) y)
  -- For the one-character string, length -y is invalid precisely at y = 1.
  let substr := safe [x,y] (if y = .val true then .fail .runtime else .val false)
  let testNull := match substr with
    | .fail e => Result.fail e
    | v => .val (isNull v)
  [plain, quotient, quotient, safe [x,y] quotient, modulo,
    safe [plain] plain, ifError quotient (.val true), testNull].map code

def unary (x : Input) : List Nat :=
  let body := division (.val true) x
  let ordinary := strict false body [x]
  let wrapped := safe [x] body
  let lastDay := safe [x] (if x = .val true then .fail .runtime else .val true)
  [castValue (fun b => if b then .val true else .fail .runtime) x,
    lastDay, safe [wrapped] wrapped, safe [ordinary] ordinary,
    castValue Result.val ordinary].map code

#print axioms unmarked
#print axioms pop_mark
#print axioms roundtrip
#print axioms unique
#print axioms strict_iff
#print axioms argument
#print axioms local_error
#print axioms wrapper_correct
#print axioms propagate
#print axioms changed_iff
#print axioms nested_argument
#print axioms nested_body
#print axioms repeated
#print axioms cast_boundary
end SafeBoundary
