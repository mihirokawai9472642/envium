use std::path::Path;
use std::process::ExitCode;

use serde::Serialize;

use crate::commands::{resolve_git_program, WINDOWS_REPO_SSH_COMMAND};
use crate::config::MachineConfig;
use crate::error::{EnviumError, Result};
use crate::files;
use crate::manifest::{normalize_slashes, FileOwner, UserManifest};
use crate::paths::{EnviumPaths, WindowsDirs};
use crate::platform::WindowsPlatform;
use crate::runner::{CommandRunner, CommandSpec};
use crate::ssh_agent::{SshAgentProvider, WINDOWS_SSH_ADD_EXE};
use crate::ui::Ui;
use crate::wsl::{merge_wsl_conf, WslClient};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorCheck {
    pub section: &'static str,
    pub name: &'static str,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn ok_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.status == CheckStatus::Ok)
            .count()
    }

    pub fn warn_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.status == CheckStatus::Warn)
            .count()
    }

    pub fn fail_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.status == CheckStatus::Fail)
            .count()
    }

    pub fn has_failures(&self) -> bool {
        self.fail_count() > 0
    }

    fn push(
        &mut self,
        section: &'static str,
        name: &'static str,
        status: CheckStatus,
        detail: impl Into<String>,
    ) {
        self.checks.push(DoctorCheck {
            section,
            name,
            status,
            detail: detail.into(),
        });
    }
}

/// Runs read-only, offline diagnostics on the Envium installation and environment.
pub fn run(
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    platform: &dyn WindowsPlatform,
    runner: &dyn CommandRunner,
    ui: &Ui,
) -> Result<ExitCode> {
    let spinner = ui.start_step("Running environment diagnostics");
    let report = run_with(paths, win_dirs, platform, runner);
    spinner.finish_ok();

    if ui.json {
        let out = serde_json::to_string_pretty(&report)
            .map_err(|err| EnviumError::Platform(format!("JSON serialization failed: {err}")))?;
        println!("{out}");
    } else {
        print_report(&report, ui);
    }

    if report.has_failures() {
        Ok(ExitCode::FAILURE)
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

/// Evaluates all read-only diagnostic checks without mutating host state.
pub fn run_with<R: CommandRunner + ?Sized>(
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    platform: &dyn WindowsPlatform,
    runner: &R,
) -> DoctorReport {
    let mut report = DoctorReport::default();

    let config = match MachineConfig::load(&paths.config_path) {
        Ok(cfg) => {
            report.push(
                "Envium",
                "config",
                CheckStatus::Ok,
                format!(
                    "{} (user={}, agent={}, repo={})",
                    paths.config_path.display(),
                    cfg.wsl_user,
                    cfg.ssh_agent,
                    cfg.repo_url
                ),
            );
            Some(cfg)
        }
        Err(err) => {
            report.push("Envium", "config", CheckStatus::Fail, err.to_string());
            None
        }
    };

    if paths.exe_path.is_file() {
        report.push(
            "Envium",
            "binary",
            CheckStatus::Ok,
            format!("present at {}", paths.exe_path.display()),
        );
    } else {
        report.push(
            "Envium",
            "binary",
            CheckStatus::Fail,
            format!(
                "missing at {} (run `envium init`)",
                paths.exe_path.display()
            ),
        );
    }

    match platform.user_path_contains(&paths.bin_dir) {
        Ok(true) => {
            report.push(
                "Envium",
                "user-path",
                CheckStatus::Ok,
                format!("{} is in user PATH", paths.bin_dir.display()),
            );
        }
        Ok(false) => {
            report.push(
                "Envium",
                "user-path",
                CheckStatus::Fail,
                format!(
                    "{} is missing from user PATH (run `envium init`)",
                    paths.bin_dir.display()
                ),
            );
        }
        Err(err) => {
            report.push("Envium", "user-path", CheckStatus::Fail, err.to_string());
        }
    }

    let repo_exists = paths.repo_dir.join(".git").is_dir();
    if repo_exists {
        report.push(
            "Envium",
            "repo",
            CheckStatus::Ok,
            format!("git repository at {}", paths.repo_dir.display()),
        );
    } else {
        report.push(
            "Envium",
            "repo",
            CheckStatus::Fail,
            format!(
                "not cloned at {} (run `envium init`)",
                paths.repo_dir.display()
            ),
        );
    }

    if let Some(cfg) = &config {
        if repo_exists {
            check_manifest(&mut report, paths, win_dirs, &cfg.wsl_user);
            check_repo_git(&mut report, &runner, &paths.repo_dir, &cfg.repo_url);
        }
    } else if repo_exists {
        check_repo_ssh_command_and_status(&mut report, &runner, &paths.repo_dir);
    }

    check_windows_tools(&mut report, &runner);
    check_ssh_agent(
        &mut report,
        platform,
        &runner,
        config.as_ref().map(|c| c.ssh_agent),
    );

    if let Some(cfg) = &config {
        let wsl = WslClient::new(&runner, &cfg.distro);
        check_wsl(&mut report, &wsl, &cfg.wsl_user);
    }

    report
}

fn check_manifest(
    report: &mut DoctorReport,
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    wsl_user: &str,
) {
    let manifest_path = paths.manifest_path();
    let manifest = match UserManifest::load(&manifest_path) {
        Ok(m) => m,
        Err(err) => {
            report.push("Envium", "manifest", CheckStatus::Fail, err.to_string());
            return;
        }
    };
    let entries = match files::resolve_entries(&paths.repo_dir, &manifest, win_dirs, wsl_user) {
        Ok(e) => e,
        Err(err) => {
            report.push("Envium", "manifest", CheckStatus::Fail, err.to_string());
            return;
        }
    };
    let sync_dirs = match files::resolve_sync_dirs(&paths.repo_dir, &manifest, win_dirs, wsl_user) {
        Ok(s) => s,
        Err(err) => {
            report.push("Envium", "manifest", CheckStatus::Fail, err.to_string());
            return;
        }
    };
    report.push(
        "Envium",
        "manifest",
        CheckStatus::Ok,
        format!(
            "{} managed file(s), {} sync dir(s), {} hook(s)",
            entries.len(),
            sync_dirs.len(),
            manifest.hooks.len()
        ),
    );
}

fn check_repo_git(
    report: &mut DoctorReport,
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    expected_url: &str,
) {
    let git_program = resolve_git_program();
    let dir_str = repo_dir.to_string_lossy();

    match runner
        .run(&CommandSpec::new(git_program).args(["-C", &dir_str, "remote", "get-url", "origin"]))
    {
        Ok(out) if out.success() => {
            let actual = out.stdout_str().trim().to_string();
            if actual == expected_url.trim() {
                report.push("Repository", "repo-origin", CheckStatus::Ok, actual);
            } else {
                report.push(
                    "Repository",
                    "repo-origin",
                    CheckStatus::Fail,
                    format!(
                        "origin `{actual}` differs from config.toml `{}` (run `envium init`)",
                        expected_url.trim()
                    ),
                );
            }
        }
        Ok(out) => {
            report.push(
                "Repository",
                "repo-origin",
                CheckStatus::Fail,
                format!(
                    "failed to read origin URL (exit {}): {}",
                    out.status_code,
                    out.stderr_str().trim()
                ),
            );
        }
        Err(err) => {
            report.push(
                "Repository",
                "repo-origin",
                CheckStatus::Fail,
                err.to_string(),
            );
        }
    }

    check_repo_ssh_command_and_status(report, runner, repo_dir);
}

fn check_repo_ssh_command_and_status(
    report: &mut DoctorReport,
    runner: &dyn CommandRunner,
    repo_dir: &Path,
) {
    let git_program = resolve_git_program();
    let dir_str = repo_dir.to_string_lossy();

    match runner.run(&CommandSpec::new(git_program).args([
        "-C",
        &dir_str,
        "config",
        "--local",
        "--get",
        "core.sshCommand",
    ])) {
        Ok(out) if out.success() => {
            let actual = out.stdout_str().trim().to_string();
            if normalize_slashes(&actual).eq_ignore_ascii_case(WINDOWS_REPO_SSH_COMMAND) {
                report.push("Repository", "repo-ssh-command", CheckStatus::Ok, actual);
            } else {
                report.push(
                    "Repository",
                    "repo-ssh-command",
                    CheckStatus::Fail,
                    format!(
                        "core.sshCommand `{actual}` should be `{WINDOWS_REPO_SSH_COMMAND}` (run `envium init`)"
                    ),
                );
            }
        }
        Ok(_) => {
            report.push(
                "Repository",
                "repo-ssh-command",
                CheckStatus::Fail,
                format!(
                    "repo-local core.sshCommand is not set (expected `{WINDOWS_REPO_SSH_COMMAND}`; run `envium init`)"
                ),
            );
        }
        Err(err) => {
            report.push(
                "Repository",
                "repo-ssh-command",
                CheckStatus::Fail,
                err.to_string(),
            );
        }
    }

    match runner.run(&CommandSpec::new(git_program).args(["-C", &dir_str, "status", "--porcelain"]))
    {
        Ok(out) if out.success() => {
            let trimmed = out.stdout_str();
            if trimmed.trim().is_empty() {
                report.push(
                    "Repository",
                    "repo-clean",
                    CheckStatus::Ok,
                    "working tree clean",
                );
            } else {
                let count = trimmed.lines().filter(|l| !l.trim().is_empty()).count();
                report.push(
                    "Repository",
                    "repo-clean",
                    CheckStatus::Warn,
                    format!("{count} uncommitted change(s) in ~/.envium/repo"),
                );
            }
        }
        Ok(out) => {
            report.push(
                "Repository",
                "repo-clean",
                CheckStatus::Fail,
                format!(
                    "git status failed (exit {}): {}",
                    out.status_code,
                    out.stderr_str().trim()
                ),
            );
        }
        Err(err) => {
            report.push(
                "Repository",
                "repo-clean",
                CheckStatus::Fail,
                err.to_string(),
            );
        }
    }
}

fn check_windows_tools(report: &mut DoctorReport, runner: &dyn CommandRunner) {
    let git_ok = runner
        .run(&CommandSpec::new(resolve_git_program()).arg("--version"))
        .is_ok_and(|o| o.success());
    let winget_ok = runner
        .run(&CommandSpec::new("winget.exe").arg("--version"))
        .is_ok_and(|o| o.success());

    match (git_ok, winget_ok) {
        (true, true) => {
            report.push(
                "Windows & SSH Agent",
                "windows-tools",
                CheckStatus::Ok,
                "git and winget are reachable",
            );
        }
        _ => {
            let mut missing = Vec::new();
            if !git_ok {
                missing.push("git");
            }
            if !winget_ok {
                missing.push("winget.exe");
            }
            report.push(
                "Windows & SSH Agent",
                "windows-tools",
                CheckStatus::Fail,
                format!("unavailable: {}", missing.join(", ")),
            );
        }
    }
}

fn check_ssh_agent(
    report: &mut DoctorReport,
    platform: &dyn WindowsPlatform,
    runner: &dyn CommandRunner,
    provider: Option<SshAgentProvider>,
) {
    if !platform.ssh_agent_pipe_exists() {
        let hint = match provider {
            Some(SshAgentProvider::OnePassword) => {
                "enable SSH Agent in 1Password Settings -> Developer"
            }
            Some(SshAgentProvider::Openssh) => "ensure Windows ssh-agent service is running",
            Some(SshAgentProvider::Bitwarden) => "enable SSH Agent in Bitwarden Desktop",
            Some(SshAgentProvider::Keeper) => "enable SSH Agent in Keeper Desktop",
            None => "run `envium init` to configure an SSH agent",
        };
        report.push(
            "Windows & SSH Agent",
            "ssh-agent",
            CheckStatus::Fail,
            format!(r"Named Pipe \\.\pipe\openssh-ssh-agent not found ({hint})"),
        );
        return;
    }

    match runner.run(&CommandSpec::new(WINDOWS_SSH_ADD_EXE).arg("-l")) {
        Ok(out) => match out.status_code {
            0 => {
                let count = out
                    .stdout_str()
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .count();
                report.push(
                    "Windows & SSH Agent",
                    "ssh-agent",
                    CheckStatus::Ok,
                    format!(r"{count} key(s) loaded behind \\.\pipe\openssh-ssh-agent"),
                );
            }
            1 => {
                report.push(
                    "Windows & SSH Agent",
                    "ssh-agent",
                    CheckStatus::Warn,
                    r"Named Pipe reachable, but no SSH keys are loaded (unlock agent / add key)",
                );
            }
            code => {
                report.push(
                    "Windows & SSH Agent",
                    "ssh-agent",
                    CheckStatus::Fail,
                    format!(
                        "ssh-add.exe -l exited with {code}: {}",
                        out.stderr_str().trim()
                    ),
                );
            }
        },
        Err(err) => {
            report.push(
                "Windows & SSH Agent",
                "ssh-agent",
                CheckStatus::Fail,
                err.to_string(),
            );
        }
    }
}

fn check_wsl<R: CommandRunner>(report: &mut DoctorReport, wsl: &WslClient<'_, R>, wsl_user: &str) {
    match wsl.is_installed() {
        Ok(true) => {
            report.push(
                "WSL Debian",
                "wsl-distro",
                CheckStatus::Ok,
                format!("{} is registered", wsl.distro()),
            );
        }
        Ok(false) => {
            report.push(
                "WSL Debian",
                "wsl-distro",
                CheckStatus::Fail,
                format!("{} is not installed (run `envium init`)", wsl.distro()),
            );
            return;
        }
        Err(err) => {
            report.push(
                "WSL Debian",
                "wsl-distro",
                CheckStatus::Fail,
                err.to_string(),
            );
            return;
        }
    }

    match wsl.check_ready() {
        Ok(Ok(())) => {
            report.push(
                "WSL Debian",
                "wsl-ready",
                CheckStatus::Ok,
                format!("{} accepts commands", wsl.distro()),
            );
        }
        Ok(Err(detail)) => {
            report.push(
                "WSL Debian",
                "wsl-ready",
                CheckStatus::Fail,
                format!("{} is not ready: {detail}", wsl.distro()),
            );
            return;
        }
        Err(err) => {
            report.push(
                "WSL Debian",
                "wsl-ready",
                CheckStatus::Fail,
                err.to_string(),
            );
            return;
        }
    }

    match wsl.is_systemd_running() {
        Ok(true) => {
            report.push(
                "WSL Debian",
                "wsl-systemd",
                CheckStatus::Ok,
                "systemd is running (PID 1)",
            );
        }
        Ok(false) => {
            report.push(
                "WSL Debian",
                "wsl-systemd",
                CheckStatus::Fail,
                "systemd is not running (run `envium init` / `wsl --shutdown`)",
            );
        }
        Err(err) => {
            report.push(
                "WSL Debian",
                "wsl-systemd",
                CheckStatus::Fail,
                err.to_string(),
            );
        }
    }

    match wsl.read_file(FileOwner::Root, wsl_user, "/etc/wsl.conf") {
        Ok(current) => {
            let current_str = current
                .as_deref()
                .map(|b| String::from_utf8_lossy(b).into_owned());
            let expected = merge_wsl_conf(current_str.as_deref(), wsl_user);
            if current.as_deref() == Some(expected.as_bytes()) {
                report.push(
                    "WSL Debian",
                    "wsl-conf",
                    CheckStatus::Ok,
                    format!("/etc/wsl.conf enables systemd and default={wsl_user}"),
                );
            } else {
                report.push(
                    "WSL Debian",
                    "wsl-conf",
                    CheckStatus::Warn,
                    format!(
                        "/etc/wsl.conf needs systemd=true and [user] default={wsl_user} (run `envium init`)"
                    ),
                );
            }
        }
        Err(err) => {
            report.push("WSL Debian", "wsl-conf", CheckStatus::Fail, err.to_string());
        }
    }

    match wsl.probe_environment(wsl_user) {
        Ok(probe) => {
            if probe.user_exists {
                report.push(
                    "WSL Debian",
                    "wsl-user",
                    CheckStatus::Ok,
                    format!("Linux user `{wsl_user}` exists"),
                );
            } else {
                report.push(
                    "WSL Debian",
                    "wsl-user",
                    CheckStatus::Fail,
                    format!("Linux user `{wsl_user}` is missing (run `envium init`)"),
                );
            }

            if probe.docker_group_member {
                report.push(
                    "WSL Debian",
                    "wsl-docker-group",
                    CheckStatus::Ok,
                    format!("`{wsl_user}` belongs to group `docker`"),
                );
            } else {
                report.push(
                    "WSL Debian",
                    "wsl-docker-group",
                    CheckStatus::Fail,
                    format!("`{wsl_user}` is not in group `docker` (run `envium init`)"),
                );
            }

            if probe.ssh_bridge_executable {
                report.push(
                    "WSL Debian",
                    "wsl-ssh-bridge",
                    CheckStatus::Ok,
                    "/mnt/c/Windows/System32/OpenSSH/ssh.exe is executable from WSL",
                );
            } else {
                report.push(
                    "WSL Debian",
                    "wsl-ssh-bridge",
                    CheckStatus::Fail,
                    "/mnt/c/Windows/System32/OpenSSH/ssh.exe is not executable from WSL",
                );
            }

            if probe.missing_tools.is_empty() {
                report.push(
                    "WSL Debian",
                    "wsl-tools",
                    CheckStatus::Ok,
                    "git, docker, gh, and mise are available in WSL",
                );
            } else {
                report.push(
                    "WSL Debian",
                    "wsl-tools",
                    CheckStatus::Fail,
                    format!(
                        "missing in WSL PATH: {} (run `envium update`)",
                        probe.missing_tools.join(", ")
                    ),
                );
            }
        }
        Err(err) => {
            report.push(
                "WSL Debian",
                "wsl-probe",
                CheckStatus::Fail,
                err.to_string(),
            );
        }
    }
}

pub(crate) fn print_report(report: &DoctorReport, ui: &Ui) {
    let sections = ["Envium", "Repository", "Windows & SSH Agent", "WSL Debian"];
    for section in sections {
        let items: Vec<&DoctorCheck> = report
            .checks
            .iter()
            .filter(|c| c.section == section)
            .collect();
        if items.is_empty() {
            continue;
        }
        println!("{}", ui.heading(section));
        for check in items {
            let tag = match check.status {
                CheckStatus::Ok => ui.ok_tag(),
                CheckStatus::Warn => ui.warn_tag(),
                CheckStatus::Fail => ui.fail_tag(),
            };
            println!("  {tag} {:<18} {}", check.name, check.detail);
        }
    }
    println!(
        "{}",
        ui.dim(&format!(
            "doctor summary: {} ok, {} warn, {} fail",
            report.ok_count(),
            report.warn_count(),
            report.fail_count()
        ))
    );
}
