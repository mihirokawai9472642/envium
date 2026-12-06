use std::fs;
use std::path::Path;

use envium::cli::{ApplyArgs, InitArgs, UpdateArgs};
use envium::commands::{apply, init, update};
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
    let check_report =
        apply::run_with(&ApplyArgs { check: true }, &paths, &win_dirs, &check_runner).unwrap();
    assert_eq!(check_report.files.created.len(), 2);
    assert_eq!(check_report.hooks.planned, vec!["check-bash"]);
    assert!(!win_dirs.user_profile.join(".wslconfig").exists());

    // apply
    let apply_runner = MockRunner::new();
    apply_runner.push_ok(b"MISSING\n"); // batch_sha256 missing
    apply_runner.push_ok(b""); // wsl write_file
    apply_runner.push_ok(b""); // wsl hook bash -n
    let apply_report = apply::run_with(
        &ApplyArgs { check: false },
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
        &UpdateArgs { check: true },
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
