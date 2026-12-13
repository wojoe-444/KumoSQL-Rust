import Base64SQL
import CodePoints
import HexSQL
import Utf8SQL

namespace CodecReplay
open ConditionalEval
abbrev Units := List Nat

def encoders (xs : Units) : List (Result Units) :=
  let hex := HexSQL.encodeBytes xs
  let base := Base64SQL.encode xs
  [.val hex, .val base, HexSQL.decodeBytes hex, Base64SQL.decode base]

def decoders (xs : Units) : List (Result Units) :=
  let hex := HexSQL.decodeBytes xs
  let base := Base64SQL.decode xs
  [hex, ifError hex .null, base, ifError base .null]

def utf8 (xs : Units) : List (Result Units) :=
  let cast := Utf8SQL.strict xs
  [cast, ifError cast .null, Utf8SQL.decode xs]

def points (b : Bool) (xs : Units) : List (Result CodePoints.Points) × List (Result Int) :=
  let ns := xs.map Int.ofNat
  let a := CodePoints.ascii ns
  let codes := CodePoints.fromArray b (some (ns.map some))
  ([.val ns, codes], [a, ifError a .null] ++
    (if b then [] else [.val (CodePoints.firstCode ns)]))

theorem bytes_round_trip (xs : Units) (h : Base64SQL.octets xs) :
    encoders xs = [.val (HexSQL.encodeBytes xs), .val (Base64SQL.encode xs),
      .val xs, .val xs] := by
  simp [encoders, HexSQL.round_trip _ h, Base64SQL.round_trip _ h]

theorem unicode_round_trip (xs : Units) (ok : ∀ n ∈ xs, Utf8SQL.scalar n) :
    utf8 (Utf8SQL.encode xs) = [.val xs, .val xs, .val xs] := by
  have cast := (Utf8SQL.exact_cast (Utf8SQL.encode xs) xs).mpr ⟨ok, rfl⟩
  simp [utf8, cast, Utf8SQL.round_trip _ ok, ifError]

theorem bytes_points (xs : Units) (h : Base64SQL.octets xs) :
    (points true xs).1 = [.val (xs.map Int.ofNat), .val (xs.map Int.ofNat)] := by
  have valid : ∀ n ∈ xs.map Int.ofNat, CodePoints.valid true n = true := by
    intro n hn
    obtain ⟨x, hx, rfl⟩ := List.mem_map.mp hn
    have := h x hx
    simp [CodePoints.valid]
    omega
  simp only [points, (CodePoints.round_trip _ _).mpr valid]

theorem unicode_points (xs : Units) (ok : ∀ x ∈ xs, Utf8SQL.scalar x) :
    CodePoints.fromArray false (some ((xs.map Int.ofNat).map some)) =
      .val (xs.map Int.ofNat) ↔ 0 ∉ xs := by
  rw [CodePoints.round_trip]
  constructor
  · intro all h
    have v := all _ (List.mem_map_of_mem h)
    simp [CodePoints.valid] at v
  · intro nz n hn
    obtain ⟨x, hx, rfl⟩ := List.mem_map.mp hn
    have bound := ok x hx
    have nonzero : x ≠ 0 := by rintro rfl; contradiction
    unfold Utf8SQL.scalar at bound
    simp [CodePoints.valid]
    omega

#print axioms unicode_points
#print axioms bytes_round_trip
#print axioms unicode_round_trip
#print axioms bytes_points
end CodecReplay
