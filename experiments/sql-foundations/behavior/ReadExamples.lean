import ReadProof

/- Independent paths for the finite parser and Input::new observations.
   Only the physical map and final dynamic decision are compared. -/
namespace PhysicalRead

private def table (name : String) (frames : List Frame := []) : Visit :=
  ⟨some [name], frames⟩

private def selfRead (recFlag : Bool) : Trace := some [[
  table "x" [⟨["X"],recFlag,some 0⟩], table "x" [⟨["X"],recFlag,none⟩]]]

private def forwardRead (recFlag : Bool) : Trace := some [[
  table "b" [⟨["a","b"],recFlag,some 0⟩],
  table "a" [⟨["a","b"],recFlag,some 1⟩],
  table "b" [⟨["a","b"],recFlag,none⟩]]]

def visits : List Trace :=
  [some [[table "x",table "x"]], selfRead false, selfRead true,
   forwardRead false, forwardRead true, some [[⟨some ["d","x"],[⟨["X"],false,none⟩]⟩]],
   some [[table "x" [⟨["X"],false,none⟩]]], some [[table "x"],[table "x"]]]

def allReads (ts : Trace) (counts : List (String × Nat)) :=
  let keys := ((ts.getD []).flatten.filterMap kept).eraseDups
  (keys.map (fun k => (k,reads ts k))) == counts

def masked (key : String) : List (String × List Visit) :=
  let one := "SELECT * FROM " ++ key
  [(one,[table key]), (one ++ " UNION ALL " ++ one,[table key,table key]),
   ("SELECT " ++ key,[]), ("SELECT * FROM d." ++ key,[⟨some ["d",key],[]⟩]),
   ("SELECT " ++ key ++ " FROM " ++ key,[table key])]

def dynamicCase (key : String) (fixture : String × List Visit) (sql : String)
    (count : Nat) (flag : Bool) :=
  let input : RustSqlx.Prepared :=
    ⟨"", [], false, [(key,RustSqlx.literal "orders")], [(key,"orders")]⟩
  let b : Before := ⟨input,sql,some [fixture.2],fun _ => true⟩
  fixture.1 == sql && reads b.trace key == count && (finish b).dynamic == flag

end PhysicalRead
