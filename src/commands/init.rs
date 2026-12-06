use std::fs;
use std::path::Path;
use std::process::ExitCode;

use dialoguer::{theme::ColorfulTheme, Input, Select};
use serde::Serialize;

use crate::cli::{ApplyArgs, InitArgs, UpdateArgs};
use crate::commands::apply::{self, ApplyReport};
use crate::commands::update::{self, UpdateReport};
use crate::commands::{resolve_git_program, WINDOWS_REPO_SSH_COMMAND};
use crate::config::{is_valid_linux_username, MachineConfig};
use crate::error::{EnviumError, Result};
use crate::files::{self, ApplyFilesReport, DestLocation};
use crate::manifest::UserManifest;
use crate::packages::{winget, BASE_WINDOWS_PACKAGE_ID};
use crate::paths::{EnviumPaths, WindowsDirs};
use crate::platform::WindowsPlatform;
use crate::runner::{CommandRunner, CommandSpec};
use crate::self_update::{self, ReleaseFetcher};
use crate::ssh_agent::{self, SshAgentProvider, SshAgentStatus};
use crate::ui::Ui;
use crate::wsl::{WslClient, DEFAULT_DISTRO};
use crate::wsl_ssh::{WindowsSshExeBridge, WslSshBridge};

const WINDOWS_GIT_SSH_COMMAND: &str =
    "C:/Windows/System32/OpenSSH/ssh.exe -o StrictHostKeyChecking=accept-new -o BatchMode=yes";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InitReport {
    pub path_added: bool,
    pub ssh_agent_status: SshAgentStatus,
    pub repo_cloned: bool,
    pub repo_remote_updated: bool,
    pub wsl_installed_now: bool,
    pub wsl_user: String,
    pub user_created: bool,
    pub docker_group_added: bool,
    pub update_report: UpdateReport,
    pub apply_report: ApplyReport,
}

/// Runs `envium init` interactively (or via flags) and prints setup progress.
pub fn run(
    args: &InitArgs,
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    platform: &dyn WindowsPlatform,
    runner: &dyn CommandRunner,
    fetcher: &dyn ReleaseFetcher,
    ui: &Ui,
) -> Result<ExitCode> {
    let current_exe = std::env::current_exe().ok();
    let report = run_with_ui(
        args,
        paths,
        win_dirs,
        current_exe.as_deref(),
        platform,
        runner,
        fetcher,
        ui,
    )?;
    if ui.json {
        let out = serde_json::to_string_pretty(&report)
            .map_err(|err| EnviumError::Platform(format!("JSON serialization failed: {err}")))?;
        println!("{out}");
        return Ok(ExitCode::SUCCESS);
    }

    if report.user_created {
        println!(
            "Created WSL user `{}`. Set a password with `wsl -d Debian -u root passwd {}` if you need interactive sudo.",
            report.wsl_user, report.wsl_user
        );
    }
    update::print_report(false, &report.update_report, ui);
    apply::print_report(false, false, &report.apply_report, true, ui);
    println!(
        "{}",
        ui.dim(&format!(
            "init complete (PATH added: {}, repo cloned: {}, repo remote updated: {}, docker group added: {})",
            report.path_added,
            report.repo_cloned,
            report.repo_remote_updated,
            report.docker_group_added
        ))
    );
    Ok(ExitCode::SUCCESS)
}

/// Idempotently initializes `~/.envium`, Windows tooling, SSH agent, `repo/`, WSL Debian,
/// and executes the initial `update` -> `apply`.
pub fn run_with<R: CommandRunner + ?Sized>(
    args: &InitArgs,
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    current_exe: Option<&Path>,
    platform: &dyn WindowsPlatform,
    runner: &R,
    fetcher: &dyn ReleaseFetcher,
) -> Result<InitReport> {
    let ui = Ui::plain();
    run_with_ui(
        args,
        paths,
        win_dirs,
        current_exe,
        platform,
        runner,
        fetcher,
        &ui,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with_ui<R: CommandRunner + ?Sized>(
    args: &InitArgs,
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    current_exe: Option<&Path>,
    platform: &dyn WindowsPlatform,
    runner: &R,
    fetcher: &dyn ReleaseFetcher,
    ui: &Ui,
) -> Result<InitReport> {
    let existing_config = if paths.config_path.exists() {
        Some(MachineConfig::load(&paths.config_path)?)
    } else {
        None
    };

    let config = resolve_init_config(args, existing_config.as_ref(), paths)?;
    if !ui.json && !args.non_interactive {
        eprintln!(
            "{} repo={}, wsl_user={}, ssh_agent={}",
            ui.heading("Configuration:"),
            config.repo_url,
            config.wsl_user,
            config.ssh_agent.display_name()
        );
    }

    paths.ensure_dirs()?;
    if let Some(running_exe) = current_exe {
        install_self_binary(running_exe, paths)?;
    }

    let path_added = platform.ensure_user_path_contains(&paths.bin_dir)?;
    config.save(&paths.config_path)?;

    let step_win = ui.start_step("Configuring Windows tooling and SSH agent");
    winget::ensure_installed(&runner, BASE_WINDOWS_PACKAGE_ID)?;
    let ssh_agent_status = ssh_agent::configure_and_verify(config.ssh_agent, &runner, platform)?;
    step_win.finish_ok();
    if matches!(ssh_agent_status, SshAgentStatus::NoKeysLoaded) && !ui.json {
        eprintln!(
            "{} {} is reachable but no SSH keys are currently loaded.",
            ui.warn_tag(),
            config.ssh_agent.display_name()
        );
    }

    let step_repo = ui.start_step("Ensuring user.envium repository");
    let (repo_cloned, repo_remote_updated) =
        ensure_repo_cloned(&runner, &config.repo_url, &paths.repo_dir)?;
    let manifest = UserManifest::load(&paths.manifest_path())?;
    step_repo.finish_ok();

    let step_wsl = ui.start_step("Configuring WSL Debian");
    let wsl = WslClient::new(&runner, &config.distro);
    let mut wsl_installed_now = false;
    if !wsl.is_installed()? {
        wsl.install_distro()?;
        wsl_installed_now = true;
    }
    if let Err(detail) = wsl.check_ready()? {
        return Err(EnviumError::WslRebootRequired(format!(
            "Debian is registered but not initialized yet ({detail}). Reboot Windows if WSL was just enabled, or run `wsl -d Debian` once to finish first-time setup, then re-run `envium init`."
        )));
    }

    let entries = files::resolve_entries(&paths.repo_dir, &manifest, win_dirs, &config.wsl_user)?;
    let (early_report, manages_wsl_conf) =
        deploy_early_wsl_files(paths, &entries, &wsl, &config.wsl_user)?;

    let user_created = wsl.ensure_user(&config.wsl_user)?;
    let conf_changed = if manages_wsl_conf {
        false
    } else {
        wsl.ensure_wsl_conf(&config.wsl_user, Some(&paths.backups_dir))?
    };
    let early_changed = !early_report.created.is_empty() || !early_report.updated.is_empty();
    if conf_changed || early_changed || !wsl.is_systemd_running()? {
        wsl.shutdown()?;
        if !wsl.is_systemd_running()? {
            return Err(EnviumError::WslRebootRequired(
                "systemd is not running yet after configuring /etc/wsl.conf. Reboot Windows if required, then re-run `envium init`."
                    .to_string(),
            ));
        }
    }
    step_wsl.finish_ok();

    let update_report = update::run_with_ui(
        &UpdateArgs {
            check: false,
            exit_code: false,
        },
        paths,
        runner,
        fetcher,
        ui,
    )?;

    let docker_group_added = wsl.ensure_docker_group(&config.wsl_user)?;
    if docker_group_added {
        wsl.terminate()?;
    }

    WindowsSshExeBridge.verify(&wsl, &config.wsl_user)?;

    let apply_report = apply::run_with_preapplied_ui(
        &ApplyArgs {
            check: false,
            pull: false,
            stat: false,
            exit_code: false,
        },
        paths,
        win_dirs,
        runner,
        if early_changed {
            Some(early_report)
        } else {
            None
        },
        ui,
    )?;

    Ok(InitReport {
        path_added,
        ssh_agent_status,
        repo_cloned,
        repo_remote_updated,
        wsl_installed_now,
        wsl_user: config.wsl_user,
        user_created,
        docker_group_added,
        update_report,
        apply_report,
    })
}

fn resolve_init_config(
    args: &InitArgs,
    existing: Option<&MachineConfig>,
    paths: &EnviumPaths,
) -> Result<MachineConfig> {
    let default_repo = args
        .repo_url
        .clone()
        .or_else(|| existing.map(|c| c.repo_url.clone()));
    let default_user = args
        .wsl_user
        .clone()
        .or_else(|| existing.map(|c| c.wsl_user.clone()))
        .or_else(current_os_username);
    let default_agent = args.ssh_agent.or_else(|| existing.map(|c| c.ssh_agent));

    if args.non_interactive {
        let repo_url = default_repo.ok_or_else(|| EnviumError::InvalidConfig {
            path: paths.config_path.clone(),
            message: "--repo-url is required in --non-interactive mode".to_string(),
        })?;
        let wsl_user = default_user.ok_or_else(|| EnviumError::InvalidConfig {
            path: paths.config_path.clone(),
            message: "--wsl-user is required in --non-interactive mode".to_string(),
        })?;
        let ssh_agent = default_agent.unwrap_or(SshAgentProvider::Openssh);
        let cfg = MachineConfig {
            repo_url,
            wsl_user,
            distro: DEFAULT_DISTRO.to_string(),
            ssh_agent,
        };
        cfg.validate(&paths.config_path)?;
        return Ok(cfg);
    }

    let theme = ColorfulTheme::default();
    let repo_url: String = match args.repo_url.clone() {
        Some(val) => val,
        None => {
            let mut prompt =
                Input::<String>::with_theme(&theme).with_prompt("user.envium Git repository URL");
            if let Some(def) = default_repo {
                prompt = prompt.default(def);
            }
            prompt
                .interact_text()
                .map_err(|err| EnviumError::Prompt(err.to_string()))?
        }
    };

    let wsl_user: String = match args.wsl_user.clone() {
        Some(val) => val,
        None => {
            let mut prompt = Input::<String>::with_theme(&theme).with_prompt("WSL Debian username");
            if let Some(def) = default_user.filter(|u| is_valid_linux_username(u)) {
                prompt = prompt.default(def);
            }
            prompt
                .interact_text()
                .map_err(|err| EnviumError::Prompt(err.to_string()))?
        }
    };

    let ssh_agent = match args.ssh_agent {
        Some(val) => val,
        None => {
            let providers = [
                SshAgentProvider::Openssh,
                SshAgentProvider::OnePassword,
                SshAgentProvider::Bitwarden,
                SshAgentProvider::Keeper,
            ];
            let labels: Vec<&str> = providers.iter().map(|p| p.display_name()).collect();
            let default_idx = default_agent
                .and_then(|d| providers.iter().position(|p| *p == d))
                .unwrap_or(0);
            let idx = Select::with_theme(&theme)
                .with_prompt("Windows SSH Agent provider")
                .items(&labels)
                .default(default_idx)
                .interact()
                .map_err(|err| EnviumError::Prompt(err.to_string()))?;
            providers[idx]
        }
    };

    let cfg = MachineConfig {
        repo_url,
        wsl_user,
        distro: DEFAULT_DISTRO.to_string(),
        ssh_agent,
    };
    cfg.validate(&paths.config_path)?;
    Ok(cfg)
}

fn current_os_username() -> Option<String> {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok()
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| is_valid_linux_username(s))
}

fn install_self_binary(running_exe: &Path, paths: &EnviumPaths) -> Result<()> {
    if !running_exe.is_file() || same_path(running_exe, &paths.exe_path) {
        return Ok(());
    }
    let staged = paths.bin_dir.join("envium.exe.init-tmp");
    fs::copy(running_exe, &staged)?;
    self_update::swap_executable(&paths.exe_path, &staged, &paths.old_exe_path)?;
    Ok(())
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        if ca == cb {
            return true;
        }
        #[cfg(windows)]
        {
            let sa = ca.to_string_lossy();
            let sb = cb.to_string_lossy();
            let sa = sa.strip_prefix(r"\\?\").unwrap_or(&sa);
            let sb = sb.strip_prefix(r"\\?\").unwrap_or(&sb);
            if sa.eq_ignore_ascii_case(sb) {
                return true;
            }
        }
    }
    #[cfg(windows)]
    {
        let sa = a.to_string_lossy();
        let sb = b.to_string_lossy();
        if sa.eq_ignore_ascii_case(&sb) {
            return true;
        }
    }
    false
}

fn deploy_early_wsl_files<R: CommandRunner>(
    paths: &EnviumPaths,
    entries: &[files::ResolvedFileEntry],
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
) -> Result<(ApplyFilesReport, bool)> {
    let mut manages_wsl_conf = false;
    let mut early_entries = Vec::new();
    for entry in entries {
        let is_wslconfig = entry.src_rel == "windows/home/.wslconfig";
        let is_wsl_conf = matches!(&entry.dest, DestLocation::Debian(p) if p == "/etc/wsl.conf");
        if is_wsl_conf {
            manages_wsl_conf = true;
        }
        if is_wslconfig || is_wsl_conf {
            early_entries.push(entry.clone());
        }
    }
    if early_entries.is_empty() {
        return Ok((ApplyFilesReport::default(), false));
    }
    let report = files::apply_files(paths, &early_entries, &[], wsl, wsl_user, false)?;
    Ok((report, manages_wsl_conf))
}

fn ensure_repo_cloned(
    runner: &dyn CommandRunner,
    repo_url: &str,
    repo_dir: &Path,
) -> Result<(bool, bool)> {
    let git_program = resolve_git_program();
    let dir_str = repo_dir.to_string_lossy().into_owned();
    if repo_dir.join(".git").exists() {
        let mut remote_updated = false;
        let current = runner.run(
            &CommandSpec::new(git_program).args(["-C", &dir_str, "remote", "get-url", "origin"]),
        )?;
        if current.success() && current.stdout_str().trim() != repo_url.trim() {
            let set_out = runner.run(
                &CommandSpec::new(git_program)
                    .args(["-C", &dir_str, "remote", "set-url", "origin", repo_url]),
            )?;
            set_out.ensure_success("git.exe remote set-url")?;
            remote_updated = true;
        }
        configure_repo_ssh_command(runner, git_program, &dir_str)?;
        return Ok((false, remote_updated));
    }
    if repo_dir.exists() {
        let mut entries = fs::read_dir(repo_dir)?;
        if entries.next().is_some() {
            return Err(EnviumError::Platform(format!(
                "{} exists and is not an empty or git-initialized directory",
                repo_dir.display()
            )));
        }
    }
    let output = runner.run(
        &CommandSpec::new(git_program)
            .env("GIT_SSH_COMMAND", WINDOWS_GIT_SSH_COMMAND)
            .args(["clone", repo_url, &dir_str]),
    )?;
    output.ensure_success("git.exe clone")?;
    configure_repo_ssh_command(runner, git_program, &dir_str)?;
    Ok((true, false))
}

fn configure_repo_ssh_command(
    runner: &dyn CommandRunner,
    git_program: &str,
    repo_dir: &str,
) -> Result<()> {
    let output = runner.run(&CommandSpec::new(git_program).args([
        "-C",
        repo_dir,
        "config",
        "--local",
        "core.sshCommand",
        WINDOWS_REPO_SSH_COMMAND,
    ]))?;
    output.ensure_success("git.exe config core.sshCommand")
}
