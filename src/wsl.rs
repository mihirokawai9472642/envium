use std::collections::BTreeMap;
use std::path::Path;

use crate::error::{EnviumError, Result};
use crate::files::{normalize_octal_mode, write_backup_file};
use crate::manifest::FileOwner;
use crate::runner::{CommandOutput, CommandRunner, CommandSpec};
use crate::wsl_ssh::WINDOWS_SSH_EXE_IN_WSL;

pub const DEFAULT_DISTRO: &str = "Debian";
const WSL_MISSING_FILE_EXIT: i32 = 42;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteFileState {
    Missing,
    Symlink,
    Regular { sha256: String, mode: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslEnvProbe {
    pub user_exists: bool,
    pub docker_group_member: bool,
    pub ssh_bridge_executable: bool,
    pub missing_tools: Vec<String>,
}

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

    /// Checks whether the distribution is initialized and accepts root commands,
    /// returning `Ok(Err(reason))` when `wsl.exe` fails so callers can surface details.
    pub fn check_ready(&self) -> Result<std::result::Result<(), String>> {
        let output = self.run_in_distro("root", &["true"], None)?;
        if output.success() {
            return Ok(Ok(()));
        }
        let stderr = output.stderr_str();
        let stdout = output.stdout_str();
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            format!("exit code {}", output.status_code)
        };
        Ok(Err(detail))
    }

    /// Returns true if the distribution is initialized and accepts root commands.
    pub fn is_ready(&self) -> Result<bool> {
        Ok(self.check_ready()?.is_ok())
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

    /// Ensures `/etc/wsl.conf` enables systemd and pins the default user while preserving
    /// any existing unrelated sections/keys and backing up the previous file when changed.
    pub fn ensure_wsl_conf(&self, wsl_user: &str, backups_dir: Option<&Path>) -> Result<bool> {
        let current = self.read_file(FileOwner::Root, wsl_user, "/etc/wsl.conf")?;
        let current_str = current
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned());
        let expected = merge_wsl_conf(current_str.as_deref(), wsl_user);
        if current.as_deref() == Some(expected.as_bytes()) {
            return Ok(false);
        }
        if let (Some(old_bytes), Some(bdir)) = (current.as_deref(), backups_dir) {
            write_backup_file(bdir, "debian/etc/wsl.conf", old_bytes)?;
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

    /// Reads raw file bytes from WSL via stdout. Returns `Ok(None)` if missing or broken symlink.
    pub fn read_file(
        &self,
        owner: FileOwner,
        wsl_user: &str,
        remote_path: &str,
    ) -> Result<Option<Vec<u8>>> {
        let exec_user = effective_user(owner, wsl_user);
        let script = r#"if [ ! -e "$1" ]; then exit 42; fi; cat "$1""#;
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

    /// Queries file presence, type, octal permissions, and SHA-256 digests in batched calls.
    pub fn batch_file_state(
        &self,
        owner: FileOwner,
        wsl_user: &str,
        remote_paths: &[&str],
    ) -> Result<BTreeMap<String, RemoteFileState>> {
        let mut out = BTreeMap::new();
        if remote_paths.is_empty() {
            return Ok(out);
        }

        let exec_user = effective_user(owner, wsl_user);
        let script = r#"set -eu; for p in "$@"; do if [ -L "$p" ]; then printf 'SYMLINK\n'; elif [ -f "$p" ]; then m=$(stat -c '%a' -- "$p"); h=$(sha256sum < "$p"); printf 'FILE %s %s\n' "$m" "${h%% *}"; else printf 'MISSING\n'; fi; done"#;

        for chunk in remote_paths.chunks(128) {
            let mut args = Vec::with_capacity(4 + chunk.len());
            args.extend(["sh", "-c", script, "_"]);
            args.extend(chunk.iter().copied());
            let output = self.run_in_distro(exec_user, &args, None)?;
            output.ensure_success("wsl.exe batch_file_state")?;

            let stdout = output.stdout_str();
            let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
            if lines.len() != chunk.len() {
                return Err(EnviumError::Platform(format!(
                    "batch_file_state expected {} line(s), got {}",
                    chunk.len(),
                    lines.len()
                )));
            }

            for (&path, line) in chunk.iter().zip(lines.iter()) {
                let state = match *line {
                    "MISSING" => RemoteFileState::Missing,
                    "SYMLINK" => RemoteFileState::Symlink,
                    other => {
                        let rest = other.strip_prefix("FILE ").ok_or_else(|| {
                            EnviumError::Platform(format!(
                                "unexpected batch_file_state line `{other}`"
                            ))
                        })?;
                        let (mode, hash) = rest.split_once(' ').ok_or_else(|| {
                            EnviumError::Platform(format!(
                                "unexpected batch_file_state line `{other}`"
                            ))
                        })?;
                        RemoteFileState::Regular {
                            sha256: hash.to_ascii_lowercase(),
                            mode: normalize_octal_mode(mode),
                        }
                    }
                };
                out.insert(path.to_string(), state);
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

    /// Runs a single read-only probe inside WSL for `envium doctor`.
    pub fn probe_environment(&self, wsl_user: &str) -> Result<WslEnvProbe> {
        let script = r#"set -eu; u="$1"; ssh_exe="$2"; if id -u "$u" >/dev/null 2>&1; then printf 'USER=1\n'; else printf 'USER=0\n'; fi; if id -nG "$u" 2>/dev/null | tr ' ' '\n' | grep -qx docker; then printf 'DOCKER=1\n'; else printf 'DOCKER=0\n'; fi; if [ -x "$ssh_exe" ]; then printf 'SSH=1\n'; else printf 'SSH=0\n'; fi; missing=""; for t in git docker gh mise; do if ! command -v "$t" >/dev/null 2>&1; then missing="$missing $t"; fi; done; printf 'MISSING=%s\n' "${missing# }""#;
        let output = self.run_in_distro(
            "root",
            &["sh", "-c", script, "_", wsl_user, WINDOWS_SSH_EXE_IN_WSL],
            None,
        )?;
        output.ensure_success("wsl.exe probe_environment")?;

        let mut user_exists = None;
        let mut docker_group_member = None;
        let mut ssh_bridge_executable = None;
        let mut missing_tools = None;

        for line in output.stdout_str().lines() {
            let trimmed = line.trim();
            if let Some(val) = trimmed.strip_prefix("USER=") {
                user_exists = Some(val == "1");
            } else if let Some(val) = trimmed.strip_prefix("DOCKER=") {
                docker_group_member = Some(val == "1");
            } else if let Some(val) = trimmed.strip_prefix("SSH=") {
                ssh_bridge_executable = Some(val == "1");
            } else if let Some(val) = trimmed.strip_prefix("MISSING=") {
                missing_tools = Some(
                    val.split_whitespace()
                        .map(ToOwned::to_owned)
                        .collect::<Vec<_>>(),
                );
            }
        }

        match (
            user_exists,
            docker_group_member,
            ssh_bridge_executable,
            missing_tools,
        ) {
            (Some(u), Some(d), Some(s), Some(m)) => Ok(WslEnvProbe {
                user_exists: u,
                docker_group_member: d,
                ssh_bridge_executable: s,
                missing_tools: m,
            }),
            _ => Err(EnviumError::Platform(
                "incomplete output from wsl.exe probe_environment".to_string(),
            )),
        }
    }
}

fn effective_user(owner: FileOwner, wsl_user: &str) -> &str {
    match owner {
        FileOwner::Root => "root",
        FileOwner::User => wsl_user,
    }
}

/// Ensures `[boot] systemd=true` and `[user] default=<wsl_user>` exist in `/etc/wsl.conf`
/// without discarding other user-configured INI sections or comments.
pub fn merge_wsl_conf(existing: Option<&str>, wsl_user: &str) -> String {
    let raw = existing.unwrap_or("");
    if raw.trim().is_empty() {
        return format!(
            "# Managed by Envium.\n\n[boot]\nsystemd=true\n\n[user]\ndefault={wsl_user}\n"
        );
    }

    let mut lines_out: Vec<String> = Vec::new();
    let mut current_section: Option<String> = None;
    let mut boot_seen = false;
    let mut boot_systemd_written = false;
    let mut user_seen = false;
    let mut user_default_written = false;

    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
            flush_section_key(
                &mut lines_out,
                current_section.as_deref(),
                wsl_user,
                &mut boot_systemd_written,
                &mut user_default_written,
            );
            let sec = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
            if sec == "boot" {
                boot_seen = true;
            } else if sec == "user" {
                user_seen = true;
            }
            current_section = Some(sec);
            lines_out.push(raw_line.to_string());
            continue;
        }

        if let Some(sec) = current_section.as_deref() {
            if !trimmed.is_empty() && !trimmed.starts_with('#') && !trimmed.starts_with(';') {
                if let Some((key, _)) = trimmed.split_once('=') {
                    let key_name = key.trim();
                    if sec == "boot" && key_name.eq_ignore_ascii_case("systemd") {
                        lines_out.push("systemd=true".to_string());
                        boot_systemd_written = true;
                        continue;
                    }
                    if sec == "user" && key_name.eq_ignore_ascii_case("default") {
                        lines_out.push(format!("default={wsl_user}"));
                        user_default_written = true;
                        continue;
                    }
                }
            }
        }

        lines_out.push(raw_line.to_string());
    }

    flush_section_key(
        &mut lines_out,
        current_section.as_deref(),
        wsl_user,
        &mut boot_systemd_written,
        &mut user_default_written,
    );

    if !boot_seen {
        if lines_out.last().is_some_and(|l| !l.trim().is_empty()) {
            lines_out.push(String::new());
        }
        lines_out.push("[boot]".to_string());
        lines_out.push("systemd=true".to_string());
    }
    if !user_seen {
        if lines_out.last().is_some_and(|l| !l.trim().is_empty()) {
            lines_out.push(String::new());
        }
        lines_out.push("[user]".to_string());
        lines_out.push(format!("default={wsl_user}"));
    }

    let mut out = lines_out.join("\n");
    out.push('\n');
    out
}

fn flush_section_key(
    lines_out: &mut Vec<String>,
    section: Option<&str>,
    wsl_user: &str,
    boot_systemd_written: &mut bool,
    user_default_written: &mut bool,
) {
    let insert_pos = lines_out
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(lines_out.len(), |i| i + 1);
    match section {
        Some("boot") if !*boot_systemd_written => {
            lines_out.insert(insert_pos, "systemd=true".to_string());
            *boot_systemd_written = true;
        }
        Some("user") if !*user_default_written => {
            lines_out.insert(insert_pos, format!("default={wsl_user}"));
            *user_default_written = true;
        }
        _ => {}
    }
}
