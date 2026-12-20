#!/usr/bin/env bash
# Configure host-level Rust build acceleration for KumoSQL-Rust on Linux / macOS.
#
# Local side effects:
#   - Writes ~/.cargo/config.toml (backing up an existing file to config.toml.bak).
#   - Creates ~/.cache/sccache (default max size 25G).
#   - With --install, installs missing sccache / cargo-nextest via `cargo install --locked`.
# Never modifies repository files.

set -euo pipefail

CACHE_SIZE="25G"
INSTALL=0
DRY_RUN=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --cache-size) CACHE_SIZE="$2"; shift 2 ;;
    --install) INSTALL=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help)
      echo "Usage: $0 [--cache-size 25G] [--install] [--dry-run]"
      exit 0
      ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done

ensure_tool() {
  local bin="$1" crate="$2"
  if command -v "$bin" >/dev/null 2>&1; then
    echo "[ok] $bin already installed"
    return
  fi
  if [[ "$INSTALL" -eq 1 ]]; then
    if [[ "$DRY_RUN" -eq 1 ]]; then
      echo "[dry-run] would run: cargo install --locked $crate"
    else
      cargo install --locked "$crate"
    fi
  else
    echo "[missing] $bin not found (re-run with --install or install via your package manager)"
  fi
}

ensure_tool sccache sccache
ensure_tool cargo-nextest cargo-nextest

LINKER_SECTION=""
OS="$(uname -s)"
if [[ "$OS" == "Linux" ]]; then
  ARCH="$(uname -m)"
  TARGET="${ARCH}-unknown-linux-gnu"
  if command -v mold >/dev/null 2>&1; then
    LINKER_SECTION="
[target.${TARGET}]
rustflags = [\"-C\", \"link-arg=-fuse-ld=mold\"]"
    echo "[ok] detected mold linker"
  elif command -v lld >/dev/null 2>&1 || command -v ld.lld >/dev/null 2>&1; then
    LINKER_SECTION="
[target.${TARGET}]
rustflags = [\"-C\", \"link-arg=-fuse-ld=lld\"]"
    echo "[ok] detected lld linker"
  else
    echo "[note] install mold or lld for faster linking on Linux (e.g. apt install mold or lld)"
  fi
fi

PYTHON_EXE=""
if [[ -n "${PYO3_PYTHON:-}" && -x "${PYO3_PYTHON}" ]]; then
  PYTHON_EXE="$PYO3_PYTHON"
elif command -v python3 >/dev/null 2>&1; then
  PYTHON_EXE="$(command -v python3)"
fi

CACHE_DIR="${HOME}/.cache/sccache"
CONFIG_PATH="${HOME}/.cargo/config.toml"

CONFIG_BODY="# Host-level build acceleration (user-global; do not commit to repo .cargo/config.toml).
[build]
rustc-wrapper = \"sccache\"
# sccache skips crates compiled with incremental compilation enabled.
incremental = false

[env]
SCCACHE_DIR = { value = \"${CACHE_DIR}\", force = false }
SCCACHE_CACHE_SIZE = { value = \"${CACHE_SIZE}\", force = false }"

if [[ -n "$PYTHON_EXE" ]]; then
  CONFIG_BODY="${CONFIG_BODY}
PYO3_PYTHON = { value = \"${PYTHON_EXE}\", force = false }"
fi

if [[ -n "$LINKER_SECTION" ]]; then
  CONFIG_BODY="${CONFIG_BODY}
${LINKER_SECTION}"
fi

if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "[dry-run] would write ${CONFIG_PATH}:"
  printf '%s\n' "$CONFIG_BODY"
  exit 0
fi

mkdir -p "$CACHE_DIR" "$(dirname "$CONFIG_PATH")"
if [[ -f "$CONFIG_PATH" ]]; then
  cp "$CONFIG_PATH" "${CONFIG_PATH}.bak"
  echo "[backup] existing config saved to ${CONFIG_PATH}.bak"
fi
printf '%s\n' "$CONFIG_BODY" > "$CONFIG_PATH"
echo "[wrote] ${CONFIG_PATH}"
echo "[done] Add 'export RUSTC_WRAPPER=sccache SCCACHE_CACHE_SIZE=${CACHE_SIZE}' to your shell rc if desired, then run: sccache --show-stats"
