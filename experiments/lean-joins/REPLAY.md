# Independent replay trial (#171)

Research only. This is not a Cargo, release, CI or runtime requirement. It
never grants a production verdict. Use the two public synthetic fixtures
only. The adapter takes no user SQL or certificate paths. It emits Lean
source to stdout by default; --check pipes it directly to the local Lean
executable. Keep the generated terms and any diagnostics local.

## Reproduce

At the repository root, run the Rust fixture round trips with
`cargo test --locked --offline -j2 -p kumosql-prover --test certificate`.
Both fixtures must first replay and then match fresh recording. From
experiments/lean-joins, with Python 3.12 and Lean 4.24.0 already on PATH,
use a fresh PowerShell session. This creates a temporary compiled module
directory; remove the printed directory after use.

```powershell
$env:LEAN_PATH = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString()))).FullName
$env:LEAN_PATH
foreach ($name in 'Join','GroupUnique','GuardedFilter','Replay') {
  lean -DwarningAsError=true -o "$env:LEAN_PATH/$name.olean" "$name.lean"
  if ($LASTEXITCODE) { throw "Failed: $name" }
}
python -B -m unittest test_replay_inputs
if ($LASTEXITCODE) { throw 'Adapter tests failed' }
python -B replay_trial.py --check
if ($LASTEXITCODE) { throw 'Replay failed' }
```

## What passed

The trial instantiates check_sound for both decoded certificates. For every
database in the typed model, each accepted pair has equal projected nullable
INT64 values with multiplicity and the same requested name. The proof uses
list equality under a shared enumeration, not a SQL ordering guarantee.
Both instantiated proofs reported only propext, Classical.choice and Quot.sound.

Of 32 join and 31 filter mutations, 17 and 16 respectively failed in the
adapter. Lean checked the other 15 per family as false acceptance predicates.
These include simulated old rule versions, forged evidence and broken edges.
A separate local Rust replay comparison accepted the two originals and rejected
all 63 mutations. These finite controls do not prove agreement between checkers.
Rejection can mean unsupported input rather than a false rewrite.

The trial asserts the rejecting stage for each case by name, not only the
totals. Twelve further digest-only controls sit outside the 63. Each one
changes a single claimed fingerprint, either before, after or schema, in one
of two ways: one changed hex digit, or another bound input's correct
fingerprint. Sources, schema, options and steps stay the valid originals.
Each control must be rejected twice, independently. The adapter must reject
the bytes, and Lean must reject the same claim after the original bytes bind.
The stale-source cases fail the narrow grammar before any fingerprint
comparison, so before these controls no trial case failed either digest
guard. Disabling one guard at a time in private scratch copies of the adapter
(before, after, schema) and of the Lean `bound` check (each field, and all
three) made the trial fail every time. For each adapter guard, exactly the
four controls for its fingerprint changed stage. Only the adapter guards are
also covered by the unit tests. The Rust checker was not run on these twelve
controls.

## Trusted boundary and decision

Python checks a fixed grouped join and a narrow two-threshold grammar with
nonnegative canonical decimal INT64 literals, fixed names and ordered layouts.
It checks the default comparison mode and verifies SHA-256 over exact ASCII
SQL and compact sorted-table JSON, then emits typed terms. This is neither
general SQL parsing nor a proof of the Python translation, Rust lowering,
hashing, decoder, GoogleSQL semantics or error behavior. One observed decoder
gap was signed zero becoming an unsigned index; the adapter now refuses signed
numeric tokens before conversion. No warehouse queries were run.

Keep Lean optional. A maintainer-led semantic change, timed comparison of
review and repair against Rust, and a separate reliance decision remain open.
