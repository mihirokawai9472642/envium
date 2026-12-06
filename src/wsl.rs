use std::collections::BTreeMap;

use crate::error::{EnviumError, Result};
use crate::manifest::FileOwner;
use crate::runner::{CommandOutput, CommandRunner, CommandSpec};

pub const DEFAULT_DISTRO: &str = "Debian";
const WSL_MISSING_FILE_EXIT: i32 = 42;

/// Boundary client for all `wsl.exe` invocations.
///
/// Every command constructed here always sets `WSL_UTF8=1` and separates `-u root`
/// system operations from `-u <user>` user-space operations. Files are transferred
/// over stdin/stdout rather than writing directly to `\\wsl.localhost`.
pub struct WslClient<'a, R: CommandRunner> {
    runner: &'a R,
    distro: String,
}

impl<'a, R: CommandRunner> WslClient<'a, R> {
    pub fn new(runner: &'a R, distro: impl Into<String>) -> Self {
        Self {
            runner,
            distro: distro.into(),
        }
    }

    pub fn distro(&self) -> &str {
        &self.distro
    }

    /// Central builder that guarantees `WSL_UTF8=1` on every `wsl.exe` invocation.
    fn build_wsl_spec(&self, args: &[&str]) -> CommandSpec {
        CommandSpec::new("wsl.exe")
            .env("WSL_UTF8", "1")
            .args(args.iter().copied())
    }

    fn run_wsl(&self, args: &[&str], stdin: Option<Vec<u8>>) -> Result<CommandOutput> {
        let mut spec = self.build_wsl_spec(args);
        if let Some(bytes) = stdin {
            spec = spec.stdin_bytes(bytes);
        }
        self.runner.run(&spec)
    }

    fn run_in_distro(
        &self,
        user: &str,
        args: &[&str],
        stdin: Option<Vec<u8>>,
    ) -> Result<CommandOutput> {
        let mut full_args = vec!["-d", &self.distro, "-u", user, "--exec"];
        full_args.extend_from_slice(args);
        self.run_wsl(&full_args, stdin)
    }

    /// Returns true if the target distribution is registered in WSL.
    pub fn is_installed(&self) -> Result<bool> {
        let output = self.run_wsl(&["--list", "--quiet"], None)?;
        if !output.success() {
            return Ok(false);
        }
        let text = output.stdout_str().replace('\0', "");
        Ok(text
            .lines()
            .map(str::trim)
            .any(|line| line.eq_ignore_ascii_case(&self.distro)))
    }

    /// Installs the Debian distribution via `wsl.exe --install -d Debian --no-launch`.
    pub fn install_distro(&self) -> Result<()> {
        let output = self.run_wsl(&["--install", "-d", &self.distro, "--no-launch"], None)?;
        if output.success() {
            return Ok(());
        }
        let combined = format!("{} {}", output.stdout_str(), output.stderr_str()).to_lowercase();
        if combined.contains("restart") || combined.contains("reboot") {
            return Err(EnviumError::WslRebootRequired(
                "Windows restart is required to finish installing WSL. Reboot Windows and re-run `envium init`."
                    .to_string(),
            ));
        }
        output.ensure_success("wsl.exe --install")
    }

    /// Shuts down all running WSL distributions so `/etc/wsl.conf` changes take effect.
    pub fn shutdown(&self) -> Result<()> {
        let output = self.run_wsl(&["--shutdown"], None)?;
        output.ensure_success("wsl.exe --shutdown")
    }

    /// Terminates only the managed distribution (e.g. for group membership refresh).
    pub fn terminate(&self) -> Result<()> {
        let output = self.run_wsl(&["--terminate", &self.distro], None)?;
        output.ensure_success("wsl.exe --terminate")
    }

    /// Returns true if the distribution is initialized and accepts root commands.
    pub fn is_ready(&self) -> Result<bool> {
        let output = self.run_in_distro("root", &["true"], None)?;
        Ok(output.success())
    }

    /// Checks whether systemd is active as PID 1 inside the distribution.
    pub fn is_systemd_running(&self) -> Result<bool> {
        let output = self.run_in_distro("root", &["test", "-d", "/run/systemd/system"], None)?;
        if output.success() {
            return Ok(true);
        }
        if output.status_code == 1 {
            return Ok(false);
        }
        let stderr = output.stderr_str().to_lowercase();
        if stderr.contains("restart") || stderr.contains("reboot") {
            return Err(EnviumError::WslRebootRequired(
                output.stderr_str().trim().to_string(),
            ));
        }
        output.ensure_success("wsl.exe systemd check")?;
        Ok(false)
    }

    /// Ensures `/etc/wsl.conf` enables systemd and pins the default user.
    pub fn ensure_wsl_conf(&self, wsl_user: &str) -> Result<bool> {
        let expected =
            format!("# Managed by Envium.\n\n[boot]\nsystemd=true\n\n[user]\ndefault={wsl_user}\n");
        let current = self.read_file(FileOwner::Root, wsl_user, "/etc/wsl.conf")?;
        if current.as_deref() == Some(expected.as_bytes()) {
            return Ok(false);
        }
        self.write_file(
            FileOwner::Root,
            wsl_user,
            "/etc/wsl.conf",
            expected.as_bytes(),
            Some("644"),
        )?;
        Ok(true)
    }

    /// Ensures the Linux user exists inside Debian (creating it as root if missing).
    pub fn ensure_user(&self, wsl_user: &str) -> Result<bool> {
        let script = r#"set -eu; if id -u "$1" >/dev/null 2>&1; then exit 0; fi; if getent group sudo >/dev/null 2>&1; then useradd -m -s /bin/bash -G sudo "$1"; else useradd -m -s /bin/bash "$1"; fi; printf 'CREATED\n'"#;
        let output = self.run_in_distro("root", &["sh", "-c", script, "_", wsl_user], None)?;
        output.ensure_success("wsl.exe ensure_user")?;
        Ok(output.stdout_str().lines().any(|l| l.trim() == "CREATED"))
    }

    /// Ensures the Linux user belongs to the `docker` group when the group exists.
    pub fn ensure_docker_group(&self, wsl_user: &str) -> Result<bool> {
        let script = r#"set -eu; if ! getent group docker >/dev/null 2>&1; then exit 0; fi; if id -nG "$1" | tr ' ' '\n' | grep -qx docker; then exit 0; fi; usermod -aG docker "$1"; printf 'ADDED\n'"#;
        let output = self.run_in_distro("root", &["sh", "-c", script, "_", wsl_user], None)?;
        output.ensure_success("wsl.exe ensure_docker_group")?;
        Ok(output.stdout_str().lines().any(|l| l.trim() == "ADDED"))
    }

    /// Reads raw file bytes from WSL via stdout. Returns `Ok(None)` if the file does not exist.
    pub fn read_file(
        &self,
        owner: FileOwner,
        wsl_user: &str,
        remote_path: &str,
    ) -> Result<Option<Vec<u8>>> {
        let exec_user = effective_user(owner, wsl_user);
        let script = r#"if [ ! -e "$1" ] && [ ! -L "$1" ]; then exit 42; fi; cat "$1""#;
        let output =
            self.run_in_distro(exec_user, &["sh", "-c", script, "_", remote_path], None)?;
        if output.status_code == WSL_MISSING_FILE_EXIT {
            return Ok(None);
        }
        output.ensure_success("wsl.exe read_file")?;
        Ok(Some(output.stdout))
    }

    /// Writes exact bytes to WSL via stdin using an atomic temporary file.
    pub fn write_file(
        &self,
        owner: FileOwner,
        wsl_user: &str,
        remote_path: &str,
        bytes: &[u8],
        mode: Option<&str>,
    ) -> Result<()> {
        let exec_user = effective_user(owner, wsl_user);
        let script = r#"set -eu; dst="$1"; mode="${2:-644}"; dir=$(dirname "$dst"); if [ -L "$dir" ]; then printf 'Refusing to write through symlinked parent directory: %s\n' "$dir" >&2; exit 1; fi; mkdir -p "$dir"; if [ -L "$dst" ]; then rm -f "$dst"; fi; tmp=$(mktemp "$dir/.envium.XXXXXX"); trap 'rm -f "${tmp-}"' EXIT; cat > "$tmp"; chmod "$mode" "$tmp"; mv -f "$tmp" "$dst"; trap - EXIT"#;
        let mut args = vec!["sh", "-c", script, "_", remote_path];
        if let Some(m) = mode {
            args.push(m);
        }
        let output = self.run_in_distro(exec_user, &args, Some(bytes.to_vec()))?;
        output.ensure_success("wsl.exe write_file")
    }

    /// Queries SHA-256 digests for many WSL files in batched `wsl.exe` invocations.
    ///
    /// Returns `None` for missing paths, `Some("SYMLINK")` for symlinks, or lowercase hex digests.
    pub fn batch_sha256(
        &self,
        owner: FileOwner,
        wsl_user: &str,
        remote_paths: &[&str],
    ) -> Result<BTreeMap<String, Option<String>>> {
        let mut out = BTreeMap::new();
        if remote_paths.is_empty() {
            return Ok(out);
        }

        let exec_user = effective_user(owner, wsl_user);
        let script = r#"set -eu; for p in "$@"; do if [ -L "$p" ]; then printf 'SYMLINK\n'; elif [ -f "$p" ]; then h=$(sha256sum < "$p"); printf '%s\n' "${h%% *}"; else printf 'MISSING\n'; fi; done"#;

        for chunk in remote_paths.chunks(128) {
            let mut args = Vec::with_capacity(4 + chunk.len());
            args.extend(["sh", "-c", script, "_"]);
            args.extend(chunk.iter().copied());
            let output = self.run_in_distro(exec_user, &args, None)?;
            output.ensure_success("wsl.exe batch_sha256")?;

            let stdout = output.stdout_str();
            let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
            if lines.len() != chunk.len() {
                return Err(EnviumError::Platform(format!(
                    "batch_sha256 expected {} line(s), got {}",
                    chunk.len(),
                    lines.len()
                )));
            }

            for (&path, line) in chunk.iter().zip(lines.iter()) {
                let value = match *line {
                    "MISSING" => None,
                    other => Some(other.to_ascii_lowercase()),
                };
                out.insert(path.to_string(), value);
            }
        }

        Ok(out)
    }

    /// Lists regular files recursively inside a WSL directory (sorted POSIX paths).
    pub fn list_files(
        &self,
        owner: FileOwner,
        wsl_user: &str,
        remote_dir: &str,
    ) -> Result<Vec<String>> {
        let exec_user = effective_user(owner, wsl_user);
        let script = r#"set -eu; if [ -L "$1" ] || [ ! -d "$1" ]; then exit 0; fi; find "$1" -type f | LC_ALL=C sort"#;
        let output = self.run_in_distro(exec_user, &["sh", "-c", script, "_", remote_dir], None)?;
        output.ensure_success("wsl.exe list_files")?;
        Ok(output
            .stdout_str()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(ToOwned::to_owned)
            .collect())
    }

    /// Deletes a file inside WSL and prunes empty parent directories up to `stop_dir`.
    pub fn delete_file_and_prune_empty_dirs(
        &self,
        owner: FileOwner,
        wsl_user: &str,
        remote_path: &str,
        stop_dir: &str,
    ) -> Result<()> {
        let exec_user = effective_user(owner, wsl_user);
        let script = r#"set -eu; rm -f -- "$1"; d=$(dirname -- "$1"); stop="${2%/}"; while [ "$d" != "$stop" ] && [ "$d" != "/" ] && [ "$d" != "." ]; do rmdir -- "$d" 2>/dev/null || break; d=$(dirname -- "$d"); done"#;
        let output = self.run_in_distro(
            exec_user,
            &["sh", "-c", script, "_", remote_path, stop_dir],
            None,
        )?;
        output.ensure_success("wsl.exe delete_file")
    }

    /// Executes a shell command inside WSL under either `root` or `<wsl_user>`.
    pub fn run_shell(
        &self,
        owner: FileOwner,
        wsl_user: &str,
        command: &str,
    ) -> Result<CommandOutput> {
        let exec_user = effective_user(owner, wsl_user);
        self.run_in_distro(exec_user, &["bash", "-lc", command], None)
    }
}

fn effective_user(owner: FileOwner, wsl_user: &str) -> &str {
    match owner {
        FileOwner::Root => "root",
        FileOwner::User => wsl_user,
    }
}
