use std::fs;
use std::path::Path;

use clap::Parser;
use clap_complete::Shell;
use envium::cli::{ApplyArgs, Cli, ColorChoice, Command, InitArgs, UpdateArgs};
use envium::commands::{apply, doctor, init, update};
use envium::config::MachineConfig;
use envium::error::{EnviumError, Result};
use envium::paths::{EnviumPaths, WindowsDirs};
use envium::platform::MockWindowsPlatform;
use envium::runner::MockRunner;
use envium::self_update::{ReleaseFetcher, ReleaseMetadata, SelfUpdateStatus};
use envium::ssh_agent::SshAgentProvider;
use tempfile::TempDir;

struct NoReleaseFetcher;

impl ReleaseFetcher for NoReleaseFetcher {
    fn fetch_latest_release(&self, repo: &str) -> Result<ReleaseMetadata> {
        Err(EnviumError::NoReleasePublished(repo.to_string()))
    }
    fn download_text(&self, _url: &str) -> Result<String> {
        unreachable!()
    }
    fn download_to_file_with_sha256(&self, _url: &str, _dest: &Path) -> Result<String> {
        unreachable!()
    }
}

fn setup_env_with_repo(tmp: &TempDir) -> (EnviumPaths, WindowsDirs) {
    let home = tmp.path().join("home");
    let win_dirs = WindowsDirs {
        user_profile: home.clone(),
        appdata: home.join("AppData").join("Roaming"),
        local_appdata: home.join("AppData").join("Local"),
    };
    fs::create_dir_all(&win_dirs.appdata).unwrap();
    fs::create_dir_all(&win_dirs.local_appdata).unwrap();

    let paths = EnviumPaths::from_home(&home);
    paths.ensure_dirs().unwrap();
    fs::create_dir_all(paths.repo_dir.join(".git")).unwrap();
    fs::write(
        paths.repo_dir.join("envium.toml"),
        r#"
[apps]
password_manager = "1password"
editor = "zed"
browser = "chrome"

[[hooks]]
name = "check-bash"
target = "debian"
user = "user"
when = "on-change"
watch = ["debian/home/.bashrc"]
command = "bash -n ~/.bashrc"
"#,
    )
    .unwrap();
    fs::create_dir_all(paths.repo_dir.join("debian/home")).unwrap();
    fs::write(paths.repo_dir.join("debian/home/.bashrc"), "echo ok\n").unwrap();
    fs::create_dir_all(paths.repo_dir.join("windows/home")).unwrap();
    fs::write(
        paths.repo_dir.join("windows/home/.wslconfig"),
        "sparseVhd=true\n",
    )
    .unwrap();

    MachineConfig {
        repo_url: "git@github.com:example/mk.envium.git".into(),
        wsl_user: "mk".into(),
        distro: "Debian".into(),
        ssh_agent: SshAgentProvider::OnePassword,
    }
    .save(&paths.config_path)
    .unwrap();

    (paths, win_dirs)
}

#[test]
fn apply_and_update_commands_respect_boundaries_and_check_mode() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_env_with_repo(&tmp);

    // apply --check
    let check_runner = MockRunner::new();
    check_runner.push_ok(b"MISSING\n"); // batch_sha256 missing
    let check_report = apply::run_with(
        &ApplyArgs {
            check: true,
            pull: false,
            stat: false,
            exit_code: false,
        },
        &paths,
        &win_dirs,
        &check_runner,
    )
    .unwrap();
    assert_eq!(check_report.files.created.len(), 2);
    assert_eq!(check_report.hooks.planned, vec!["check-bash"]);
    assert!(!win_dirs.user_profile.join(".wslconfig").exists());

    // apply
    let apply_runner = MockRunner::new();
    apply_runner.push_ok(b"MISSING\n"); // batch_sha256 missing
    apply_runner.push_ok(b""); // wsl write_file
    apply_runner.push_ok(b""); // wsl hook bash -n
    let apply_report = apply::run_with(
        &ApplyArgs {
            check: false,
            pull: false,
            stat: false,
            exit_code: false,
        },
        &paths,
        &win_dirs,
        &apply_runner,
    )
    .unwrap();
    assert_eq!(apply_report.files.created.len(), 2);
    assert_eq!(apply_report.hooks.executed, vec!["check-bash"]);
    assert!(win_dirs.user_profile.join(".wslconfig").is_file());

    // update --check: never runs git pull or winget upgrade --all
    let upd_runner = MockRunner::new();
    // 4 windows pkgs: Git.Git, 1Password, Zed, Chrome -> all missing in check
    upd_runner.push_status(1, b"", b"");
    upd_runner.push_status(1, b"", b"");
    upd_runner.push_status(1, b"", b"");
    upd_runner.push_status(1, b"", b"");
    // debian check: dpkg-query, extrepo check, apt-get simulate
    upd_runner.push_ok(b"");
    upd_runner.push_ok(b"docker-ce\ngithub-cli\nmise\n");
    upd_runner.push_ok(b"");

    let upd_report = update::run_with(
        &UpdateArgs {
            check: true,
            exit_code: false,
        },
        &paths,
        &upd_runner,
        &NoReleaseFetcher,
    )
    .unwrap();
    assert_eq!(upd_report.self_update, SelfUpdateStatus::NoReleasePublished);
    assert_eq!(upd_report.winget.pending_install.len(), 4);
    assert_eq!(upd_report.debian.missing_extrepos.len(), 3);
    for spec in upd_runner.recorded() {
        assert_ne!(spec.program, "git.exe");
        assert!(!spec.args.iter().any(|a| a == "--all"));
    }
}

#[test]
fn init_handles_reboot_required_and_idempotent_resume() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_env_with_repo(&tmp);
    let platform = MockWindowsPlatform::new(win_dirs.clone());
    let running_exe = tmp.path().join("downloads_envium.exe");
    fs::write(&running_exe, b"exe-bytes").unwrap();

    let args = InitArgs {
        non_interactive: true,
        repo_url: None,
        wsl_user: None,
        ssh_agent: None,
    };

    // First run: systemd still inactive after shutdown -> returns WslRebootRequired cleanly.
    let runner_reboot = MockRunner::new();
    runner_reboot.push_ok(b"Git.Git"); // winget Git.Git installed
    runner_reboot.push_ok(b"AgileBits.1Password"); // winget 1Password installed
    runner_reboot.push_ok(b"256 SHA256:k key\n"); // ssh-add -l
    runner_reboot.push_ok(b"git@github.com:example/mk.envium.git\n"); // git remote get-url origin
    runner_reboot.push_ok(b""); // git config --local core.sshCommand
    runner_reboot.push_ok(b"Debian\n"); // wsl --list --quiet
    runner_reboot.push_ok(b""); // wsl.is_ready
    runner_reboot.push_ok(b""); // ensure_user
    runner_reboot.push_status(42, b"", b""); // read /etc/wsl.conf -> missing
    runner_reboot.push_ok(b""); // write /etc/wsl.conf
    runner_reboot.push_ok(b""); // wsl --shutdown
    runner_reboot.push_status(1, b"", b""); // is_systemd_running -> still false

    let err = init::run_with(
        &args,
        &paths,
        &win_dirs,
        Some(&running_exe),
        &platform,
        &runner_reboot,
        &NoReleaseFetcher,
    )
    .unwrap_err();
    assert!(matches!(err, EnviumError::WslRebootRequired(_)));
    assert!(paths.exe_path.is_file());
    assert!(paths.config_path.is_file());
    // Early .wslconfig deploy ran before wsl --shutdown.
    assert!(win_dirs.user_profile.join(".wslconfig").is_file());

    // Second run (after reboot): resumes idempotently and finishes update + apply.
    let runner_resume = MockRunner::new();
    runner_resume.push_ok(b"Git.Git"); // winget Git.Git
    runner_resume.push_ok(b"AgileBits.1Password"); // winget 1Password
    runner_resume.push_ok(b"256 SHA256:k key\n"); // ssh-add -l
    runner_resume.push_ok(b"git@github.com:example/mk.envium.git\n"); // git remote get-url origin
    runner_resume.push_ok(b""); // git config --local core.sshCommand
    runner_resume.push_ok(b"Debian\n"); // wsl --list --quiet
    runner_resume.push_ok(b""); // wsl.is_ready
    runner_resume.push_ok(b""); // ensure_user
    runner_resume.push_ok(b"# Managed by Envium.\n\n[boot]\nsystemd=true\n\n[user]\ndefault=mk\n"); // read /etc/wsl.conf
    runner_resume.push_ok(b""); // is_systemd_running -> true
                                // update: 4 winget checks (all installed, non-self-updating Git.Git no upgrade)
    runner_resume.push_ok(b"Git.Git");
    runner_resume.push_status(1, b"", b""); // no upgrade for Git.Git
    runner_resume.push_ok(b"AgileBits.1Password");
    runner_resume.push_ok(b"ZedIndustries.Zed");
    runner_resume.push_ok(b"Google.Chrome");
    // update: debian sync (all installed, no missing extrepos, 3x extrepo update, apt-get update, apt-mark manual, simulate upgrade, upgrade -y)
    runner_resume.push_ok(b"ca-certificates:installed\ncurl:installed\ngit:installed\nextrepo:installed\ndocker-ce:installed\ndocker-ce-cli:installed\ncontainerd.io:installed\ndocker-buildx-plugin:installed\ndocker-compose-plugin:installed\ngh:installed\nmise:installed\n");
    runner_resume.push_ok(b""); // no missing extrepos
    runner_resume.push_ok(b""); // extrepo update docker-ce
    runner_resume.push_ok(b""); // extrepo update github-cli
    runner_resume.push_ok(b""); // extrepo update mise
    runner_resume.push_ok(b""); // apt-get update
    runner_resume.push_ok(b""); // apt-mark manual
    runner_resume.push_ok(b""); // simulate upgrade
    runner_resume.push_ok(b""); // apt-get upgrade -y
                                // ensure_docker_group -> added -> terminate
    runner_resume.push_ok(b"ADDED\n");
    runner_resume.push_ok(b""); // wsl --terminate Debian
                                // WindowsSshExeBridge verify
    runner_resume.push_ok(b"");
    // apply: batch_sha256 missing, write_file, hook
    runner_resume.push_ok(b"MISSING\n");
    runner_resume.push_ok(b"");
    runner_resume.push_ok(b"");

    let report = init::run_with(
        &args,
        &paths,
        &win_dirs,
        Some(&paths.exe_path),
        &platform,
        &runner_resume,
        &NoReleaseFetcher,
    )
    .unwrap();
    assert!(!report.path_added); // already added in first run
    assert!(report.docker_group_added);
    assert!(win_dirs.user_profile.join(".wslconfig").is_file());
}

#[test]
fn init_clones_with_non_interactive_ssh_and_detects_uninitialized_wsl() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let win_dirs = WindowsDirs {
        user_profile: home.clone(),
        appdata: home.join("AppData").join("Roaming"),
        local_appdata: home.join("AppData").join("Local"),
    };
    fs::create_dir_all(&win_dirs.appdata).unwrap();
    fs::create_dir_all(&win_dirs.local_appdata).unwrap();
    let paths = EnviumPaths::from_home(&home);
    paths.ensure_dirs().unwrap();
    let platform = MockWindowsPlatform::new(win_dirs.clone());

    let args = InitArgs {
        non_interactive: true,
        repo_url: Some("git@github.com:example/mk.envium.git".into()),
        wsl_user: Some("mk".into()),
        ssh_agent: Some(SshAgentProvider::Openssh),
    };

    // Pre-create envium.toml inside repo_dir when git clone runs is mocked by creating it beforehand,
    // except ensure_repo_cloned checks `.git`. Keep repo_dir empty until after clone? No, UserManifest::load
    // runs right after ensure_repo_cloned, so test clone env when `.git` is absent and manifest check fails,
    // OR check recorded git clone args directly!
    let runner = MockRunner::new();
    runner.push_ok(b"Git.Git"); // winget Git.Git
    runner.push_ok(b"256 SHA256:k key\n"); // ssh-add -l
    runner.push_ok(b""); // git.exe clone
    runner.push_ok(b""); // git.exe config --local core.sshCommand

    // Fails at UserManifest::load because mocked git clone didn't actually populate repo_dir,
    // which still lets us verify the exact git.exe clone command & GIT_SSH_COMMAND!
    let _ = init::run_with(
        &args,
        &paths,
        &win_dirs,
        None,
        &platform,
        &runner,
        &NoReleaseFetcher,
    );
    let recorded = runner.recorded();
    let clone_cmd = recorded
        .iter()
        .find(|c| c.args.first().map(String::as_str) == Some("clone"))
        .expect("git clone command should be invoked");
    let ssh_cmd = clone_cmd
        .env
        .iter()
        .find(|(k, _)| k == "GIT_SSH_COMMAND")
        .map(|(_, v)| v.as_str())
        .unwrap();
    assert!(ssh_cmd.contains("StrictHostKeyChecking=accept-new"));
    assert!(ssh_cmd.contains("BatchMode=yes"));
    assert!(recorded.iter().any(|c| {
        c.args.windows(4).any(|w| {
            w == [
                "config",
                "--local",
                "core.sshCommand",
                "C:/Windows/System32/OpenSSH/ssh.exe",
            ]
        })
    }));

    // Uninitialized WSL distro triggers WslRebootRequired before ensure_user.
    fs::create_dir_all(paths.repo_dir.join(".git")).unwrap();
    fs::write(paths.repo_dir.join("envium.toml"), "").unwrap();
    let runner_uninit = MockRunner::new();
    runner_uninit.push_ok(b"Git.Git");
    runner_uninit.push_ok(b"256 SHA256:k key\n");
    runner_uninit.push_ok(b"git@github.com:example/mk.envium.git\n"); // git remote get-url origin
    runner_uninit.push_ok(b""); // git config --local core.sshCommand
    runner_uninit.push_status(1, b"", b""); // wsl --list --quiet -> missing
    runner_uninit.push_ok(b""); // wsl --install
    runner_uninit.push_status(1, b"", b""); // wsl.is_ready -> false
    let err = init::run_with(
        &args,
        &paths,
        &win_dirs,
        None,
        &platform,
        &runner_uninit,
        &NoReleaseFetcher,
    )
    .unwrap_err();
    assert!(matches!(err, EnviumError::WslRebootRequired(_)));
}

#[test]
fn init_updates_mismatched_origin_remote_url_and_deploys_wslconfig_before_shutdown() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_env_with_repo(&tmp);
    let platform = MockWindowsPlatform::new(win_dirs.clone());
    let args = InitArgs {
        non_interactive: true,
        repo_url: Some("git@github.com:example/mk.envium.git".into()),
        wsl_user: Some("mk".into()),
        ssh_agent: Some(SshAgentProvider::OnePassword),
    };

    let runner = MockRunner::new();
    runner.push_ok(b"Git.Git");
    runner.push_ok(b"AgileBits.1Password");
    runner.push_ok(b"256 SHA256:k key\n");
    // Existing repo has HTTPS origin -> init updates it to SSH URL.
    runner.push_ok(b"https://github.com/example/mk.envium\n");
    runner.push_ok(b""); // git remote set-url origin
    runner.push_ok(b""); // git config --local core.sshCommand
    runner.push_ok(b"Debian\n");
    runner.push_ok(b""); // is_ready
    runner.push_ok(b""); // ensure_user
    runner.push_ok(b"# Managed by Envium.\n\n[boot]\nsystemd=true\n\n[user]\ndefault=mk\n"); // /etc/wsl.conf already matches
    runner.push_ok(b""); // wsl --shutdown triggered by .wslconfig change!
    runner.push_ok(b""); // is_systemd_running -> true
    runner.push_ok(b"Git.Git");
    runner.push_status(1, b"", b"");
    runner.push_ok(b"AgileBits.1Password");
    runner.push_ok(b"ZedIndustries.Zed");
    runner.push_ok(b"Google.Chrome");
    runner.push_ok(b"ca-certificates:installed\ncurl:installed\ngit:installed\nextrepo:installed\ndocker-ce:installed\ndocker-ce-cli:installed\ncontainerd.io:installed\ndocker-buildx-plugin:installed\ndocker-compose-plugin:installed\ngh:installed\nmise:installed\n");
    runner.push_ok(b"");
    runner.push_ok(b""); // extrepo update x3
    runner.push_ok(b"");
    runner.push_ok(b"");
    runner.push_ok(b""); // apt update
    runner.push_ok(b""); // apt-mark manual
    runner.push_ok(b""); // simulate
    runner.push_ok(b""); // upgrade
    runner.push_ok(b""); // docker group (no change)
    runner.push_ok(b""); // ssh bridge verify
    runner.push_ok(b"MISSING\n"); // apply batch_sha256
    runner.push_ok(b""); // write .bashrc
    runner.push_ok(b""); // hook

    let report = init::run_with(
        &args,
        &paths,
        &win_dirs,
        None,
        &platform,
        &runner,
        &NoReleaseFetcher,
    )
    .unwrap();
    assert!(report.repo_remote_updated);
    assert!(!report.repo_cloned);
    let recorded = runner.recorded();
    assert!(recorded.iter().any(|c| {
        c.args.windows(4).any(|w| {
            w == [
                "remote",
                "set-url",
                "origin",
                "git@github.com:example/mk.envium.git",
            ]
        })
    }));
    assert!(recorded.iter().any(|c| {
        c.args.windows(4).any(|w| {
            w == [
                "config",
                "--local",
                "core.sshCommand",
                "C:/Windows/System32/OpenSSH/ssh.exe",
            ]
        })
    }));
    assert!(recorded
        .iter()
        .any(|c| c.program == "wsl.exe" && c.args.iter().any(|a| a == "--shutdown")));
    assert!(report
        .apply_report
        .files
        .changed_sources
        .contains("windows/home/.wslconfig"));
    assert!(report
        .apply_report
        .files
        .created
        .iter()
        .any(|d| d.ends_with(".wslconfig")));
}

#[test]
fn init_triggers_hook_watching_early_wslconfig() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_env_with_repo(&tmp);
    fs::write(
        paths.repo_dir.join("envium.toml"),
        r#"
[[hooks]]
name = "watch-wslconfig"
target = "windows"
when = "on-change"
watch = ["windows/home/.wslconfig"]
command = "Write-Output wslconfig-updated"
"#,
    )
    .unwrap();
    let platform = MockWindowsPlatform::new(win_dirs.clone());
    let args = InitArgs {
        non_interactive: true,
        repo_url: Some("git@github.com:example/mk.envium.git".into()),
        wsl_user: Some("mk".into()),
        ssh_agent: Some(SshAgentProvider::OnePassword),
    };

    let runner = MockRunner::new();
    runner.push_ok(b"Git.Git");
    runner.push_ok(b"AgileBits.1Password");
    runner.push_ok(b"256 SHA256:k key\n");
    runner.push_ok(b"git@github.com:example/mk.envium.git\n"); // git remote get-url origin
    runner.push_ok(b""); // git config core.sshCommand
    runner.push_ok(b"Debian\n");
    runner.push_ok(b""); // is_ready
    runner.push_ok(b""); // ensure_user
    runner.push_ok(b"# Managed by Envium.\n\n[boot]\nsystemd=true\n\n[user]\ndefault=mk\n"); // read /etc/wsl.conf
    runner.push_ok(b""); // wsl --shutdown
    runner.push_ok(b""); // is_systemd_running
    runner.push_ok(b"Git.Git");
    runner.push_status(1, b"", b"");
    runner.push_ok(b"ca-certificates:installed\ncurl:installed\ngit:installed\nextrepo:installed\ndocker-ce:installed\ndocker-ce-cli:installed\ncontainerd.io:installed\ndocker-buildx-plugin:installed\ndocker-compose-plugin:installed\ngh:installed\nmise:installed\n");
    runner.push_ok(b"");
    runner.push_ok(b""); // extrepo update x3
    runner.push_ok(b"");
    runner.push_ok(b"");
    runner.push_ok(b""); // apt update
    runner.push_ok(b""); // apt-mark manual
    runner.push_ok(b""); // simulate
    runner.push_ok(b""); // upgrade
    runner.push_ok(b""); // docker group
    runner.push_ok(b""); // ssh bridge verify
    runner.push_ok(b"MISSING\n"); // apply batch_file_state (.bashrc)
    runner.push_ok(b""); // write .bashrc
    runner.push_ok(b"wslconfig-updated\n"); // watch-wslconfig hook

    let report = init::run_with(
        &args,
        &paths,
        &win_dirs,
        None,
        &platform,
        &runner,
        &NoReleaseFetcher,
    )
    .unwrap();
    assert_eq!(report.apply_report.hooks.executed, vec!["watch-wslconfig"]);
    assert_eq!(
        report.apply_report.hooks.outputs,
        vec![(
            "watch-wslconfig".to_string(),
            "wslconfig-updated\n".to_string()
        )]
    );
}

#[test]
fn machine_config_load_save_and_validation() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.toml");

    let missing = MachineConfig::load(&cfg_path).unwrap_err();
    assert!(matches!(missing, EnviumError::ConfigNotFound(_)));

    let valid = MachineConfig {
        repo_url: "git@github.com:mk/mk.envium.git".into(),
        wsl_user: "mk".into(),
        distro: "Debian".into(),
        ssh_agent: SshAgentProvider::OnePassword,
    };
    valid.save(&cfg_path).unwrap();
    assert_eq!(MachineConfig::load(&cfg_path).unwrap(), valid);

    let bad_user = MachineConfig {
        wsl_user: "BadUser".into(),
        ..valid.clone()
    };
    assert!(bad_user.validate(&cfg_path).is_err());

    let bad_distro = MachineConfig {
        distro: "Ubuntu".into(),
        ..valid.clone()
    };
    assert!(bad_distro.validate(&cfg_path).is_err());

    let empty_url = MachineConfig {
        repo_url: "   ".into(),
        ..valid
    };
    assert!(empty_url.validate(&cfg_path).is_err());
}

#[cfg(unix)]
#[test]
fn system_command_runner_pipes_large_stdin_and_handles_broken_pipe() {
    use envium::runner::{CommandRunner, CommandSpec, SystemCommandRunner};

    let runner = SystemCommandRunner;
    let payload = vec![b'x'; 128 * 1024];
    let wc_out = runner
        .run(
            &CommandSpec::new("sh")
                .args(["-c", "wc -c"])
                .stdin_bytes(payload),
        )
        .unwrap();
    assert!(wc_out.success());
    assert_eq!(wc_out.stdout_str().trim(), (128 * 1024).to_string());

    // Writing >64 KiB to a process that exits immediately without reading stdin must not error with BrokenPipe.
    let bp_out = runner
        .run(&CommandSpec::new("true").stdin_bytes(vec![b'y'; 128 * 1024]))
        .unwrap();
    assert!(bp_out.success());
}

#[test]
fn apply_pull_fast_forwards_clean_repo_and_rejects_dirty_or_check_combo() {
    assert!(Cli::try_parse_from(["envium", "apply", "--pull", "--check"]).is_err());
    let doctor_cli = Cli::try_parse_from(["envium", "doctor"]).unwrap();
    assert!(matches!(doctor_cli.command, Command::Doctor));

    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_env_with_repo(&tmp);

    // Defensive check at command level too.
    let combo_err = apply::run_with(
        &ApplyArgs {
            check: true,
            pull: true,
            stat: false,
            exit_code: false,
        },
        &paths,
        &win_dirs,
        &MockRunner::new(),
    )
    .unwrap_err();
    assert!(combo_err.to_string().contains("--pull"));

    // Dirty working tree refuses to pull before invoking `git pull`.
    let dirty_runner = MockRunner::new();
    dirty_runner.push_ok(b" M envium.toml\n");
    let dirty_err = apply::run_with(
        &ApplyArgs {
            check: false,
            pull: true,
            stat: false,
            exit_code: false,
        },
        &paths,
        &win_dirs,
        &dirty_runner,
    )
    .unwrap_err();
    assert!(dirty_err.to_string().contains("uncommitted changes"));
    assert_eq!(dirty_runner.recorded().len(), 1);

    // Clean working tree runs `git pull --ff-only` then deploys files and runs hooks.
    let pull_runner = MockRunner::new();
    pull_runner.push_ok(b""); // git status --porcelain
    pull_runner.push_ok(b"Already up to date.\n"); // git pull --ff-only
    pull_runner.push_ok(b"MISSING\n"); // batch_file_state
    pull_runner.push_ok(b""); // write_file
    pull_runner.push_ok(b""); // hook
    let rep = apply::run_with(
        &ApplyArgs {
            check: false,
            pull: true,
            stat: false,
            exit_code: false,
        },
        &paths,
        &win_dirs,
        &pull_runner,
    )
    .unwrap();
    assert!(rep.repo_pulled);
    assert_eq!(rep.files.created.len(), 2);
    assert!(pull_runner
        .recorded()
        .iter()
        .any(|c| c.args.windows(2).any(|w| w == ["pull", "--ff-only"])));
}

#[test]
fn doctor_reports_healthy_and_degraded_environments_without_mutating() {
    use std::process::ExitCode;

    use envium::commands::doctor::CheckStatus;
    use envium::platform::WindowsPlatform;
    use envium::ui::Ui;

    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_env_with_repo(&tmp);
    fs::write(&paths.exe_path, b"exe").unwrap();
    let platform = MockWindowsPlatform::new(win_dirs.clone());
    platform.ensure_user_path_contains(&paths.bin_dir).unwrap();

    // 1. All checks OK
    let healthy_runner = MockRunner::new();
    healthy_runner.push_ok(b"git@github.com:example/mk.envium.git\n"); // repo-origin
    healthy_runner.push_ok(b"C:/Windows/System32/OpenSSH/ssh.exe\n"); // repo-ssh-command
    healthy_runner.push_ok(b""); // repo-clean
    healthy_runner.push_ok(b"git version 2.47.0\n"); // git --version
    healthy_runner.push_ok(b"v1.9.0\n"); // winget --version
    healthy_runner.push_ok(b"256 SHA256:k key\n"); // ssh-add -l
    healthy_runner.push_ok(b"Debian\n"); // wsl --list --quiet
    healthy_runner.push_ok(b""); // wsl check_ready
    healthy_runner.push_ok(b""); // wsl is_systemd_running
    healthy_runner.push_ok(b"# Managed by Envium.\n\n[boot]\nsystemd=true\n\n[user]\ndefault=mk\n"); // /etc/wsl.conf
    healthy_runner.push_ok(b"USER=1\nDOCKER=1\nSSH=1\nMISSING=\n"); // probe_environment

    let ok_rep = doctor::run_with(&paths, &win_dirs, &platform, &healthy_runner);
    assert!(!ok_rep.has_failures(), "unexpected failures: {ok_rep:?}");
    assert_eq!(ok_rep.warn_count(), 0, "unexpected warnings: {ok_rep:?}");
    assert_eq!(ok_rep.ok_count(), 18);
    assert_eq!(
        doctor::run(
            &paths,
            &win_dirs,
            &platform,
            &{
                let r = MockRunner::new();
                r.push_ok(b"git@github.com:example/mk.envium.git\n");
                r.push_ok(b"C:/Windows/System32/OpenSSH/ssh.exe\n");
                r.push_ok(b"");
                r.push_ok(b"git version 2.47.0\n");
                r.push_ok(b"v1.9.0\n");
                r.push_ok(b"256 SHA256:k key\n");
                r.push_ok(b"Debian\n");
                r.push_ok(b"");
                r.push_ok(b"");
                r.push_ok(b"# Managed by Envium.\n\n[boot]\nsystemd=true\n\n[user]\ndefault=mk\n");
                r.push_ok(b"USER=1\nDOCKER=1\nSSH=1\nMISSING=\n");
                r
            },
            &Ui::plain(),
        )
        .unwrap(),
        ExitCode::SUCCESS
    );

    // 2. Degraded environment collects FAIL and WARN across components cleanly.
    fs::remove_file(&paths.exe_path).unwrap();
    platform.set_pipe_exists(false);
    let deg_runner = MockRunner::new();
    deg_runner.push_ok(b"https://github.com/example/other.git\n"); // origin mismatch -> Fail
    deg_runner.push_status(1, b"", b""); // core.sshCommand missing -> Fail
    deg_runner.push_ok(b" M envium.toml\n"); // dirty -> Warn
    deg_runner.push_ok(b"git version 2.47.0\n");
    deg_runner.push_status(1, b"", b""); // winget missing -> Fail
    deg_runner.push_ok(b"Debian\n");
    deg_runner.push_ok(b""); // check_ready
    deg_runner.push_status(1, b"", b""); // systemd down -> Fail
    deg_runner.push_status(42, b"", b""); // /etc/wsl.conf missing -> Warn
    deg_runner.push_ok(b"USER=1\nDOCKER=0\nSSH=0\nMISSING=docker gh\n"); // multiple Fail

    let deg_rep = doctor::run_with(&paths, &win_dirs, &platform, &deg_runner);
    assert!(deg_rep.has_failures());
    assert_eq!(deg_rep.warn_count(), 2);
    let check = |name: &str| {
        deg_rep
            .checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("missing check {name}"))
            .status
    };
    assert_eq!(check("binary"), CheckStatus::Fail);
    assert_eq!(check("repo-origin"), CheckStatus::Fail);
    assert_eq!(check("repo-ssh-command"), CheckStatus::Fail);
    assert_eq!(check("repo-clean"), CheckStatus::Warn);
    assert_eq!(check("windows-tools"), CheckStatus::Fail);
    assert_eq!(check("ssh-agent"), CheckStatus::Fail);
    assert_eq!(check("wsl-systemd"), CheckStatus::Fail);
    assert_eq!(check("wsl-conf"), CheckStatus::Warn);
    assert_eq!(check("wsl-docker-group"), CheckStatus::Fail);
    assert_eq!(check("wsl-ssh-bridge"), CheckStatus::Fail);
    assert_eq!(check("wsl-tools"), CheckStatus::Fail);
}

#[test]
fn cli_ux_options_json_exit_codes_progress_and_hints_work() {
    use std::process::ExitCode;

    use envium::manifest::UserManifest;
    use envium::packages::{debian, winget, PackagePlan};
    use envium::ui::{error_hint, Ui};
    use envium::wsl::{WslClient, DEFAULT_DISTRO};

    // 1. Global flags & completions parsing
    let parsed = Cli::try_parse_from([
        "envium",
        "--color",
        "always",
        "-v",
        "--json",
        "apply",
        "--check",
        "--stat",
        "--exit-code",
    ])
    .unwrap();
    assert_eq!(parsed.color, ColorChoice::Always);
    assert!(parsed.verbose);
    assert!(parsed.json);
    match parsed.command {
        Command::Apply(a) => {
            assert!(a.check && a.stat && a.exit_code && !a.pull);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let comp = Cli::try_parse_from(["envium", "completions", "powershell"]).unwrap();
    match comp.command {
        Command::Completions(c) => assert_eq!(c.shell, Shell::PowerShell),
        other => panic!("unexpected command: {other:?}"),
    }

    // 2. Color resolution, diff styling, and error hints
    assert!(Ui::resolve_color(ColorChoice::Auto, true, false, false));
    assert!(!Ui::resolve_color(ColorChoice::Auto, true, true, false));
    assert!(!Ui::resolve_color(ColorChoice::Auto, false, false, false));
    assert!(!Ui::resolve_color(ColorChoice::Always, true, false, true));
    assert!(Ui::resolve_color(ColorChoice::Always, false, true, false));
    assert!(!Ui::resolve_color(ColorChoice::Never, true, false, false));

    let colored_ui = Ui {
        color: true,
        verbose: false,
        json: false,
        is_tty_stderr: false,
    };
    let colored_diff = colored_ui.format_diff("--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new\n");
    assert!(colored_diff.contains("\x1b["));
    assert_eq!(Ui::plain().format_diff("--- a\n+new\n"), "--- a\n+new\n");
    assert!(error_hint(&EnviumError::ConfigNotFound("x".into()))
        .unwrap()
        .contains("envium init"));
    assert!(error_hint(&EnviumError::SshAgentVerification {
        provider: "1password".into(),
        reason: "no pipe".into(),
    })
    .unwrap()
    .contains("envium doctor"));

    // 3. apply --exit-code & --json + update --exit-code
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_env_with_repo(&tmp);

    let apply_change_runner = MockRunner::new();
    apply_change_runner.push_ok(b"MISSING\n");
    let json_ui = Ui::new(ColorChoice::Never, false, true);
    let code = apply::run(
        &ApplyArgs {
            check: true,
            pull: false,
            stat: true,
            exit_code: true,
        },
        &paths,
        &win_dirs,
        &apply_change_runner,
        &json_ui,
    )
    .unwrap();
    assert_eq!(code, ExitCode::from(2));

    let upd_change_runner = MockRunner::new();
    upd_change_runner.push_status(1, b"", b"");
    upd_change_runner.push_status(1, b"", b"");
    upd_change_runner.push_status(1, b"", b"");
    upd_change_runner.push_status(1, b"", b"");
    upd_change_runner.push_ok(b"");
    upd_change_runner.push_ok(b"docker-ce\n");
    upd_change_runner.push_ok(b"");
    let upd_code = update::run(
        &UpdateArgs {
            check: true,
            exit_code: true,
        },
        &paths,
        &upd_change_runner,
        &NoReleaseFetcher,
        &json_ui,
    )
    .unwrap();
    assert_eq!(upd_code, ExitCode::from(2));

    // Steady-state update returns SUCCESS even with --exit-code
    let upd_clean_runner = MockRunner::new();
    upd_clean_runner.push_ok(b"Git.Git");
    upd_clean_runner.push_status(1, b"", b"");
    upd_clean_runner.push_ok(b"AgileBits.1Password");
    upd_clean_runner.push_ok(b"ZedIndustries.Zed");
    upd_clean_runner.push_ok(b"Google.Chrome");
    upd_clean_runner.push_ok(b"ca-certificates:installed\ncurl:installed\ngit:installed\nextrepo:installed\ndocker-ce:installed\ndocker-ce-cli:installed\ncontainerd.io:installed\ndocker-buildx-plugin:installed\ndocker-compose-plugin:installed\ngh:installed\nmise:installed\n");
    upd_clean_runner.push_ok(b"");
    upd_clean_runner.push_ok(b"");
    let clean_code = update::run(
        &UpdateArgs {
            check: true,
            exit_code: true,
        },
        &paths,
        &upd_clean_runner,
        &NoReleaseFetcher,
        &Ui::plain(),
    )
    .unwrap();
    assert_eq!(clean_code, ExitCode::SUCCESS);

    // 4. Package list formatting & progress callbacks
    let pkgs: Vec<String> = (1..=18).map(|i| format!("pkg-{i}")).collect();
    assert!(update::format_package_list(&pkgs, false).contains("and 3 more (use -v"));
    assert!(update::format_package_list(&pkgs, true).contains("pkg-18"));

    let manifest = UserManifest::parse_str("", Path::new("envium.toml")).unwrap();
    let plan = PackagePlan::from_manifest(&manifest);
    let p_runner = MockRunner::new();
    p_runner.push_status(1, b"", b"");
    p_runner.push_ok(b"");
    let mut win_msgs = Vec::new();
    winget::sync_with_progress(&p_runner, &plan.windows[..1], false, &mut |m| {
        win_msgs.push(m.to_string())
    })
    .unwrap();
    assert!(win_msgs.iter().any(|m| m.contains("installing Git.Git")));

    let d_runner = MockRunner::new();
    d_runner.push_ok(b"");
    d_runner.push_ok(b"");
    d_runner.push_ok(b"");
    let wsl = WslClient::new(&d_runner, DEFAULT_DISTRO);
    let mut deb_msgs = Vec::new();
    debian::sync_with_progress(&wsl, "mk", &plan, true, &mut |m| {
        deb_msgs.push(m.to_string())
    })
    .unwrap();
    assert!(deb_msgs
        .iter()
        .any(|m| m.contains("simulating apt upgrades")));

    // 5. Serializable reports produce valid JSON
    let rep_json = serde_json::to_string(&doctor::run_with(
        &paths,
        &win_dirs,
        &MockWindowsPlatform::new(win_dirs.clone()),
        &MockRunner::new(),
    ))
    .unwrap();
    assert!(rep_json.contains("\"checks\""));
}
