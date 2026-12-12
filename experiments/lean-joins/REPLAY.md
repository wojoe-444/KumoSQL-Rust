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
foreach ($name in 'Join','GroupUnique','GuardedFilter','Replay','TrialPins') {
  lean -DwarningAsError=true -o "$env:LEAN_PATH/$name.olean" "$name.lean"
  if ($LASTEXITCODE) { throw "Failed: $name" }
}
python -B -m unittest test_replay_inputs test_replay_trial
if ($LASTEXITCODE) { throw 'Adapter tests failed' }
python -B replay_trial.py --check
if ($LASTEXITCODE) { throw 'Lean replay failed' }
python -B replay_rust.py
if ($LASTEXITCODE) { throw 'Rust replay failed' }
```

## What passed

The trial instantiates check_sound for both decoded certificates. For every
database in the typed model, each accepted pair has equal projected nullable
INT64 values with multiplicity and the same requested name. The proof uses
list equality under a shared enumeration, not a SQL ordering guarantee.
Both instantiated proofs reported only propext, Classical.choice and Quot.sound.
`--check` requires a successful Lean exit and exactly one dependency report
for each of `grouped_leftSound` and `filterSound`. It also requires one
axiom-free report for each of 42 named rejection proofs (30 rule and 12
digest controls) and four projection-drift proofs. Previously removing every anonymous rejection example
after generation still passed both positive audits. It rejects unexpected output,
duplicate entries and other axioms. This checks Lean 4.24.0's diagnostic format,
not the authenticity of the compiler or imports. For local debugging of rejected
output, generate the synthetic source without `--check` and run Lean directly.

Of 32 join and 31 filter mutations, 17 and 16 respectively failed in the
adapter. Lean checked the other 15 per family as false acceptance predicates.
These include simulated old rule versions, forged evidence and broken edges.
The Rust driver receives certificate JSON as a string so it can decode each
case independently without losing duplicate fields. A separate 18-case wire
probe uses both original files, including their whitespace. For each fixture,
both paths admit the original and a 16,384-byte object. Rust also replays a
16,385-byte object, a positional certificate array and a positional first step;
the Python adapter refuses all three before Lean. Rust rejects a positional
certificate with an altered SQL fingerprint at replay. Both paths reject
duplicate and extra top-level fields and a floating-point format version.
These are observations about the tested decoders, not a promise to support
array encodings or a proof of agreement on arbitrary bytes. The adapter's
size limit and object-only shape remain intentional.

Run `python -B replay_rust.py` here with the Rust toolchain and cached Cargo
dependencies, without Lean. It builds a temporary offline consumer of the local
prover, seeded from a copy of the workspace lockfile. The temporary directory
is removed on exit; an explicitly configured Cargo target cache can persist.
For the 77 shared requests Python reserializes the parsed certificates rather
than passing the original bytes. For these requests and the 18 separate wire
probes Rust checks the received certificate string against Python's SHA-256
before decoding. This detects transport drift, not a dishonest generator.
Rust must decode all 77 shared requests and replay with its own default options.
For each positive request, Rust also holds the certificate and inputs fixed
and changes one caller option at a time. Disabling name comparison must
invalidate the binding. Ordered observation, extended syntax and coupled
ties must each be unsupported. These eight Rust-only probes are separate
from the shared mutation counts below.
The audit requires both originals accepted, and checks each of the 63 mutations
and 12 digest controls by name: 55 invalid and 20 unsupported. Unsupported does
not establish a false rewrite. Shared fixture generation and finite outcomes
do not prove checker agreement or independent validation of the JSON decoder.

Both runners pin the SHA-256 of each family's named negative requests, sorted
by name with compact, sorted-key JSON. This detects silent test drift such as
swapping stale-before and stale-after inputs with identical rejection stages.
Review the changed requests before updating pins. The pins protect the test
inventory, not certificate validity; every request still needs replay.

The trial asserts the rejecting stage for each case by name, not only the
totals. Twelve further digest-only controls sit outside the 63. Each one
changes a single claimed fingerprint, either before, after or schema, in one
of two ways: one changed hex digit, or another bound input's correct
fingerprint. Sources, schema, options and steps stay the valid originals.
Each control must be rejected twice, independently. The adapter must reject
the bytes, and Lean must reject the same claim after the original bytes bind.
The adapter checks both SQL digests before matching the grammar. Stale SQL
fails there; stale schema fails layout comparison before its digest check.
Disabling one guard at a time in private scratch copies of the adapter
(before, after, schema) and of the Lean `bound` check (each field, and all
three) made the trial fail every time. For each adapter guard, exactly the
four controls for its fingerprint changed stage. Only the adapter guards are
also covered by the Python unit tests. The two Rust fixture tests independently
recreate all twelve mutations. Each must decode as a certificate and then fail
replay with `ReplayError::Invalid`, not merely fail deserialization.

## Trusted boundary and decision

`TrialPins.lean` fixes the two typed requests and their digests separately
from generated terms. Each generated soundness statement names the fixed
request and requires definitional equality of the translated input to it.
As a control, changing both projections from `id` to `k` after translation
still satisfies the generic rule checker but provably differs from the pin.
This tests adapter drift, not a valid rehash of a different SQL request.
The pins do not prove their own correspondence to SQL or SHA-256.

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
For that comparison, pin the same semantic change and baseline for both paths.
Record active review and repair minutes separately from build time, defects
found by each path, and any changes to trusted translations or expected stages.
Rerun both audits and report unresolved differences before deciding reliance.
