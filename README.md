# Envium

An opinionated, single-binary Windows CLI (`envium.exe`) that provisions and enforces a unified Windows + WSL (Debian) development environment from a `user.envium` configuration repository.

## Concepts

- **One-way enforcement**: Your `user.envium` repository (cloned to `%USERPROFILE%\.envium\repo`) is the single source of truth.
- **No-pollution local layout** under `%USERPROFILE%\.envium`:
  - `bin/envium.exe` (registered on user `PATH`)
  - `config.toml` (minimal machine-local configuration written by `init`)
  - `repo/` (cloned `user.envium` repository)
  - `backups/` (pre-overwrite/delete backups for Windows and WSL files; latest 10 generations kept)
- **Opinionated standard stack**:
  - **WSL**: `Debian` with `systemd=true`, default user, and `docker` group membership.
  - **Windows SSH Agent**: Named Pipe (`\\.\pipe\openssh-ssh-agent`) backed by OpenSSH, 1Password, Bitwarden, or Keeper; WSL delegates via Windows `ssh.exe` (isolated behind `WslSshBridge`).
  - **Packages**: `winget` (explicit IDs only, skipping upgrades on self-updating apps) + Debian `apt` & `extrepo` (`docker-ce`, `github-cli`, `mise`) + host-ready `docker` and `mise`.

## Commands

- `envium init`: Interactive setup (`~/.envium`, user `PATH`, `Git.Git`, SSH Agent setup & check, `user.envium` clone, WSL Debian setup with idempotent reboot resume, initial `update` -> `apply`).
- `envium apply [--check [--stat] | --pull] [--exit-code]`: File-only deployment from `repo/` to Windows and WSL with SHA-256 diffing, unified backup in `backups/`, and `[[hooks]]` execution. Use `--pull` to verify a clean working tree and run `git pull --ff-only` before applying.
- `envium update [--check] [--exit-code]`: Package-only update (`envium.exe` self-update via GitHub Releases with SHA-256 verification + `winget` + Debian `apt`/`extrepo`). Does not `git pull` `repo/`.
- `envium doctor`: Offline, read-only diagnostics covering `~/.envium`, `PATH`, `repo/` (`origin`, `core.sshCommand`, clean status), Windows SSH agent, and WSL Debian (`systemd`, `docker` group, SSH bridge, core tools).
- `envium completions <shell>`: Generates shell completions (`powershell`, `bash`, `zsh`, etc.).

Global flags: `--color <auto|always|never>`, `-v`/`--verbose`, `--json`.

## `user.envium` Specification (`envium.toml`)

```toml
[apps]
password_manager = "1password" # "1password" | "bitwarden" | "keeper" | "none"
editor = "zed"                 # "zed" | "vscode" | "neovim" | "none"
browser = "chrome"             # "chrome" | "firefox" | "edge" | "brave" | "none"

[packages.windows]
extra = [
  "Microsoft.PowerToys",
  { id = "Google.Antigravity", self_updating = true },
]

[packages.debian]
extrepos = []
apt = ["jq", "bash-completion"]

[[files]]
src = "debian/home/.local/bin/example"
target = "debian"
dest = "~/.local/bin/example"
mode = "755"

[[sync_dirs]]
src = "debian/home/.gemini/config/plugins/env-core"

[[hooks]]
name = "validate-bashrc"
target = "debian"
user = "user"
when = "on-change"
watch = ["debian/home/.bashrc"]
command = "bash -n ~/.bashrc"
```

### Convention file mapping

| Repo path | Destination | Default owner | Default line ending |
| --- | --- | --- | --- |
| `debian/home/<rel>` | `/home/<user>/<rel>` | `<user>` | LF |
| `debian/etc/<rel>` | `/etc/<rel>` | `root` | LF |
| `windows/home/<rel>` | `%USERPROFILE%\<rel>` | — | CRLF |
| `windows/appdata/<rel>` | `%APPDATA%\<rel>` | — | CRLF |
| `windows/localappdata/<rel>` | `%LOCALAPPDATA%\<rel>` | — | CRLF |

Binary files (containing NUL bytes) and files with `line_ending = "raw"` are copied verbatim.

## Development

```bash
docker compose build
docker compose run --rm dev cargo test
docker compose run --rm dev cargo clippy --all-targets -- -D warnings
docker compose run --rm dev cargo test --target x86_64-pc-windows-gnu --no-run
docker compose run --rm dev cargo build --release --target x86_64-pc-windows-gnu
```

To run the cross-compiled Windows test executables from Windows PowerShell:

```powershell
Push-Location \\wsl.localhost\Debian\home\mk\projects\envium
try {
    Get-ChildItem target\x86_64-pc-windows-gnu\debug\build\envium\*\out\*_tests-*.exe | ForEach-Object {
        & $_.FullName
        if ($LASTEXITCODE -ne 0) { throw "Test suite failed: $($_.Name)" }
    }
} finally {
    Pop-Location
}
```
