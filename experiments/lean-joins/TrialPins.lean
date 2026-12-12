import Replay

namespace JoinTrial.Replay

private def orders := ("orders", [("id", "INT64"), ("k", "INT64")])

def grouped_leftPin : Inputs :=
  ⟨⟨"orders", 0, "id", .groupedLeft "dim" 1 0⟩, ⟨"orders", 0, "id", .scan⟩,
   [("dim", [("k", "INT64")]), orders],
   ⟨"8b9b721c10bd1f0cc3f877fc4e20fdb8a215e9bbc53e26e4c3ab47886828c5dd",
    "43db986add7f7c99821930aa3c5e898956436f752a875dd3e65f7ea8f67e3f38",
    "d747687e5e8ce192b4207eb9f64826a4963bf29b835f88c275ec481a57fd845d"⟩,
   true, true, false, false⟩

def filterPin : Inputs :=
  ⟨⟨"orders", 0, "id", .conjunction ⟨1, 10⟩ ⟨1, 5⟩⟩, ⟨"orders", 0, "id", .filter ⟨1, 10⟩⟩,
   [orders],
   ⟨"938d7b25a92eabd5da1085e289418a2f6612b358906a8af96aee195ee992fd9b",
    "415f88528618f77fce5d04be106ae16bccf9aaca41e9bc74f4f92a7a327162d7",
    "01cf7257a16d2f86d16380199ef9179d2ad5b6bfe28c29eb55a9989f11879f95"⟩,
   true, true, false, false⟩

def changedProjection (request : Inputs) : Inputs :=
  { request with before := { request.before with projection := 1, outputName := "k" },
                 after := { request.after with projection := 1, outputName := "k" } }

theorem changed_ne (request : Inputs) (original : request.before.projection = 0) :
    changedProjection request ≠ request := by
  intro equal
  have impossible : 1 = 0 := (congrArg (fun input : Inputs => input.before.projection) equal).trans original
  contradiction

end JoinTrial.Replay
