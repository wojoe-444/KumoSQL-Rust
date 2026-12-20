# Local build and test acceleration

Keep machine-specific compiler wrappers, linkers, and Python paths in your **user-level** Cargo configuration (`~/.cargo/config.toml`) and shell environment. Do **not** check them into a repository `.cargo/config.toml`, which breaks CI and other platforms.

## What this sets up

1. **`sccache`** (`RUSTC_WRAPPER=sccache`) with a 25 GiB local disk cache (`~/.cache/sccache`) and `incremental = false` in `~/.cargo/config.toml`. Cargo incremental compilation prevents `sccache` from caching crates; disabling it allows cross-worktree cache hits for third-party dependencies and workspace crates.
2. **`cargo-nextest`** for faster, per-test parallel execution (`cargo nextest run --locked --workspace --all-features`).
3. **A fast linker**:
   - **Windows (`x86_64-pc-windows-gnu`)**: the `ld.lld.exe` bundled in rustup's `llvm-tools` / `stable` toolchain with `-C linker-flavor=ld`.
   - **Windows (`x86_64-pc-windows-msvc`)**: `lld-link.exe` (or `rust-lld`).
   - **Linux (`x86_64-unknown-linux-gnu`)**: `mold` or `lld` (`-C link-arg=-fuse-ld=mold` or `-fuse-ld=lld`).
   - **macOS**: the system `ld_prime` linker is already fast (Xcode 15+); `sccache` and `cargo-nextest` provide the main speedup.
4. **Local Python (`PYO3_PYTHON`)** so `cargo check --locked --manifest-path bindings/python/Cargo.toml` works locally without waiting for CI.

## One-step setup

### Windows (PowerShell)

```powershell
powershell -ExecutionPolicy Bypass -File scripts/setup-dev-speed.ps1
```

Local side effects:
- Installs `sccache.exe` and `cargo-nextest.exe` into `%USERPROFILE%\.cargo\bin\` (verified via GitHub release SHA-256 checksums, or skipped if already installed).
- Writes `%USERPROFILE%\.cargo\config.toml` (backing up any existing file to `config.toml.bak`).
- Sets persistent User environment variables `RUSTC_WRAPPER`, `SCCACHE_DIR`, `SCCACHE_CACHE_SIZE`, and `PYO3_PYTHON` (when a local Python is detected, such as `uv`-managed CPython).
- Creates `%USERPROFILE%\.cache\sccache` (bounded to 25 GiB).

### Linux / macOS

```sh
bash scripts/setup-dev-speed.sh
```

Local side effects:
- Checks for `sccache`, `cargo-nextest`, and `mold`/`lld` (prints package-manager install commands or installs via `cargo install --locked` when `--install` is passed).
- Writes `~/.cargo/config.toml` (backing up any existing file to `config.toml.bak`).
- Creates `~/.cache/sccache` (bounded to 25 GiB).

## Verifying the setup

```sh
sccache --show-stats
cargo nextest --version
cargo check --locked --manifest-path bindings/python/Cargo.toml
```

After compiling in one worktree and then compiling in a second clean worktree, `sccache --show-stats` should show increasing `Cache hits (Rust)` with ~1 ms average cache read time.
