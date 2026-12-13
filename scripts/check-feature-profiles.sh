#!/usr/bin/env bash
# Check the `kumosql` feature profiles (docs/feature-profiles.md). Run from the repository root.
#
#   scripts/check-feature-profiles.sh deps         dependency counts and forbidden crates (fast)
#   scripts/check-feature-profiles.sh features     `cargo check` of the facade with each feature alone
#   scripts/check-feature-profiles.sh independent  build and test copies of examples/profiles outside the workspace
#   scripts/check-feature-profiles.sh sizes        release binary sizes of examples/profiles
#   scripts/check-feature-profiles.sh all          all of the above
#
# Everything is local: cargo may download missing crates into its cache, nothing else is sent.
set -euo pipefail

root="$(pwd)"
[[ -f "$root/crates/kumosql/Cargo.toml" ]] || { echo "run from the repository root" >&2; exit 2; }

# name | kumosql features (with default features off) | example package | crates that must be absent
profiles=(
  "parser|parser,formatter|kumosql-profile-parser|kumosql-bq kumosql-prover kumosql-pipeline kumosql-eval rsa rand chrono-tz csv"
  "proof|proof|kumosql-profile-proof|kumosql-bq kumosql-pipeline kumosql-eval kumosql-types rsa chrono-tz csv"
  "project|dataform,lineage|kumosql-profile-project|kumosql-eval kumosql-duckdb kumosql-analysis kumosql-rewrite rsa zip roxmltree chrono-tz"
  "rewrite|rewrite||kumosql-analysis kumosql-assets kumosql-duckdb rsa zip roxmltree"
  "local (default)|local||"
  "local + mcp|local,mcp||"
)
# The HTTPS stack: absent from every profile except `bigquery`.
https="reqwest hyper hyper-util native-tls openssl openssl-sys rustls h2"

packages() { # unique packages in the normal dependency graph of `cargo tree` args
  cargo tree --locked -e normal --prefix none --no-dedupe "$@" \
    | sed -E 's/ \((\*|proc-macro)\)//g; s/ \(.*\)$//' | sort -u
}

absent() { # $1 profile, $2 package list, rest: forbidden crate names
  local name="$1" list="$2"; shift 2
  local bad=0
  for crate in "$@"; do
    if grep -q "^$crate v" <<<"$list"; then
      echo "error: profile '$name' depends on $crate" >&2
      bad=1
    fi
  done
  return $bad
}

deps() {
  echo "| Profile | Features (default-features = false) | Packages | Workspace crates |"
  echo "| --- | --- | ---: | ---: |"
  local status=0
  for row in "${profiles[@]}"; do
    IFS='|' read -r name features _ forbidden <<<"$row"
    local list
    list="$(packages -p kumosql --no-default-features --features "$features")"
    absent "$name" "$list" $forbidden $https || status=1
    printf '| %s | `%s` | %s | %s |\n' "$name" "$features" \
      "$(wc -l <<<"$list" | tr -d ' ')" "$(grep -c '^kumosql' <<<"$list")"
  done
  local list
  list="$(packages -p kumosql --no-default-features --features local,bigquery)"
  printf '| %s | `%s` | %s | %s |\n' "local + bigquery" "local,bigquery" \
    "$(wc -l <<<"$list" | tr -d ' ')" "$(grep -c '^kumosql' <<<"$list")"
  grep -q '^reqwest v' <<<"$list" || { echo "error: bigquery does not build reqwest" >&2; status=1; }
  # The ordinary dependency (`kumosql = "…"`, default features) stays free of HTTPS.
  absent "default" "$(packages -p kumosql)" $https || status=1
  # Each example application resolves exactly its profile, nothing more.
  for row in "${profiles[@]}"; do
    IFS='|' read -r name features example forbidden <<<"$row"
    [[ -n "$example" ]] || continue
    absent "$example" "$(packages -p "$example")" $forbidden $https || status=1
  done
  return $status
}

features() {
  local list
  list="$(cargo metadata --locked --format-version 1 --no-deps \
    | node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>{const p=JSON.parse(s).packages.find(p=>p.name==="kumosql");console.log(Object.keys(p.features).filter(f=>f!=="default").join("\n"))})')"
  cargo check --locked -p kumosql --no-default-features --all-targets
  for feature in $list; do
    echo "== kumosql --no-default-features --features $feature"
    cargo check --locked -p kumosql --no-default-features --features "$feature" --all-targets
  done
}

independent() {
  local work="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/kumosql-profiles"
  rm -rf "$work" && mkdir -p "$work"
  local kumosql_path
  kumosql_path="$(cd crates/kumosql && pwd -W 2>/dev/null || pwd)"
  for row in "${profiles[@]}"; do
    IFS='|' read -r name _ example _ <<<"$row"
    [[ -n "$example" ]] || continue
    local dir="$work/$example"
    cp -r "examples/profiles/${example#kumosql-profile-}" "$dir"
    rm -rf "$dir/target"
    # Its own workspace, and the repository's lockfile so the versions are the pinned ones.
    sed -i.bak -E "s#path = \"[^\"]*crates/kumosql\"#path = \"${kumosql_path//\\//}\"#" "$dir/Cargo.toml"
    rm -f "$dir/Cargo.toml.bak"
    printf '\n[workspace]\n' >>"$dir/Cargo.toml"
    cp Cargo.lock "$dir/Cargo.lock"
    echo "== independent $example ($dir)"
    (cd "$dir" && CARGO_TARGET_DIR="$root/target/profiles-independent" cargo test --quiet)
    # Same packages and versions as inside the workspace.
    diff <(packages -p "$example" | grep -v '^kumosql') \
      <(cd "$dir" && packages | grep -v '^kumosql') \
      || { echo "error: $example resolves differently outside the workspace" >&2; return 1; }
  done
}

sizes() {
  echo "| Example | Release binary (bytes) |"
  echo "| --- | ---: |"
  for row in "${profiles[@]}"; do
    IFS='|' read -r _ _ example _ <<<"$row"
    [[ -n "$example" ]] || continue
    cargo build --locked --release --quiet -p "$example"
    local bin="target/release/$example"
    [[ -f "$bin" ]] || bin="$bin.exe"
    printf '| `%s` | %s |\n' "$example" "$(wc -c <"$bin" | tr -d ' ')"
  done
}

case "${1:-all}" in
  deps) deps ;;
  features) features ;;
  independent) independent ;;
  sizes) sizes ;;
  all) deps && features && independent && sizes ;;
  *) echo "usage: $0 [deps|features|independent|sizes|all]" >&2; exit 2 ;;
esac
