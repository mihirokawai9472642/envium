# AGENTS.md

Instructions for coding agents working in Envium (`envium`).

## Project overview

Envium is a Windows-native Rust CLI (`envium.exe`) that orchestrates a unified Windows + WSL (Debian) development environment from a `user.envium` repository (such as `mk.envium`).

- **One-way enforcement**: `%USERPROFILE%\.envium\repo` is the single source of truth. There is no bidirectional sync or state database.
- **No-pollution layout**: All local Envium state lives under `%USERPROFILE%\.envium` (`bin/envium.exe`, `config.toml`, `repo/`, `backups/`).
- **WSL boundary**: Every `wsl.exe` invocation sets `WSL_UTF8=1`. System operations use `-u root` and user file operations use `-u <user>`. Files are transferred over stdin/stdout (never writing directly via `\\wsl.localhost`).
- **Three-layer packages**:
  1. Windows (`winget`): baseline `Git.Git`, selected slots, and explicit extras. Never runs `winget upgrade --all`; skips upgrading `self_updating` apps.
  2. Debian (`apt` + `extrepo`): baseline `ca-certificates`, `curl`, `git`, `extrepo`, plus `extrepo` sources `docker-ce`, `github-cli`, `mise`.
  3. Project-level (`docker` / `mise`): prepared as plug-and-play host runtimes; Envium never manages project tool versions.

## Commands

Run builds and checks inside the Docker dev container (`compose.yaml`). Windows-side `cargo.exe` with standalone `rust-mingw` lacks `dlltool.exe` on `PATH` and a C compiler for `aws-lc-sys`, so cross-compile Windows test binaries in Docker and execute them from PowerShell:

- `docker compose run --rm dev cargo fmt --check`
- `docker compose run --rm dev cargo clippy --all-targets -- -D warnings`
- `docker compose run --rm dev cargo test`
- `docker compose run --rm dev cargo clippy --target x86_64-pc-windows-gnu --all-targets -- -D warnings`
- `docker compose run --rm dev cargo test --target x86_64-pc-windows-gnu --no-run`
- `docker compose run --rm dev cargo build --release --target x86_64-pc-windows-gnu`

To execute the cross-compiled Windows test binaries on the Windows host (PowerShell):

- `Get-ChildItem target\x86_64-pc-windows-gnu\debug\build\envium\*\out\*_tests-*.exe | ForEach-Object { & $_.FullName; if ($LASTEXITCODE -ne 0) { throw "Failed: $($_.Name)" } }`

## Code style

- Files, comments, and commit messages are in English.
- Keep `src/platform/` and `src/runner.rs` boundaries clean so domain logic remains unit-testable on Linux without mutating the host.
- Always route `wsl.exe` calls through `WslClient` so `WSL_UTF8=1` and user separation are guaranteed.
- Do not mutate `%USERPROFILE%\.envium`, Windows `PATH`, `winget`, or WSL `Debian` during automated tests.
