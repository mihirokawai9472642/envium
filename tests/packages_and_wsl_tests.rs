use std::path::Path;

use envium::manifest::{FileOwner, UserManifest};
use envium::packages::{debian, winget, PackagePlan};
use envium::paths::WindowsDirs;
use envium::platform::{append_windows_path_entry, MockWindowsPlatform};
use envium::runner::MockRunner;
use envium::ssh_agent::{self, SshAgentProvider, SshAgentStatus};
use envium::wsl::{merge_wsl_conf, RemoteFileState, WslClient, DEFAULT_DISTRO};
use envium::wsl_ssh::{WindowsSshExeBridge, WslSshBridge};
use tempfile::TempDir;

#[test]
fn package_plan_deduplicates_and_preserves_self_updating() {
    let manifest = UserManifest::parse_str(
        r#"
[apps]
password_manager = "1password"
editor = "zed"
browser = "chrome"

[packages.windows]
extra = [
  "Microsoft.PowerToys",
  { id = "ZedIndustries.Zed", self_updating = false },
  { id = "Google.Antigravity", self_updating = true },
]

[packages.debian]
extrepos = ["docker-ce", "custom-repo"]
apt = ["jq", "git", "ripgrep"]
"#,
        Path::new("envium.toml"),
    )
    .unwrap();

    let plan = PackagePlan::from_manifest(&manifest);
    assert!(plan
        .windows
        .iter()
        .any(|p| p.id == "Git.Git" && !p.self_updating));
    // Slot says Zed is self_updating = true, so extra cannot downgrade it to false.
    let zed = plan
        .windows
        .iter()
        .find(|p| p.id == "ZedIndustries.Zed")
        .unwrap();
    assert!(zed.self_updating);
    assert!(plan
        .windows
        .iter()
        .any(|p| p.id == "Microsoft.PowerToys" && !p.self_updating));

    // `git` is already in bootstrap apt so it is not duplicated in debian_apt.
    assert!(!plan.debian_apt.contains(&"git".to_string()));
    assert!(plan.debian_apt.contains(&"mise".to_string()));
    assert!(plan.debian_apt.contains(&"ripgrep".to_string()));
    assert_eq!(
        plan.debian_extrepos,
        vec!["docker-ce", "github-cli", "mise", "custom-repo"]
    );
}

#[test]
fn winget_never_runs_upgrade_all_and_skips_self_updating_upgrades() {
    let manifest = UserManifest::parse_str(
        r#"
[apps]
editor = "zed"

[packages.windows]
extra = ["Microsoft.PowerToys"]
"#,
        Path::new("envium.toml"),
    )
    .unwrap();
    let plan = PackagePlan::from_manifest(&manifest);

    let runner = MockRunner::new();
    // 1. Git.Git: installed, upgrade available -> upgraded
    runner.push_ok(b"Git.Git");
    runner.push_ok(b"Git.Git  2.47.0  2.48.0");
    runner.push_ok(b"");
    // 2. ZedIndustries.Zed: installed, self_updating -> skipped upgrade
    runner.push_ok(b"ZedIndustries.Zed");
    // 3. Microsoft.PowerToys: missing -> installed
    runner.push_status(1, b"", b"");
    runner.push_ok(b"");

    let report = winget::sync(&runner, &plan.windows, false).unwrap();
    assert_eq!(report.upgraded, vec!["Git.Git"]);
    assert_eq!(report.skipped_self_updating, vec!["ZedIndustries.Zed"]);
    assert_eq!(report.installed, vec!["Microsoft.PowerToys"]);

    for spec in runner.recorded() {
        assert!(!spec.args.iter().any(|a| a == "--all"));
        assert!(spec.args.iter().any(|a| a == "--exact"));
    }
}

#[test]
fn debian_sync_runs_root_with_wsl_utf8_and_extrepo() {
    let manifest = UserManifest::parse_str("", Path::new("envium.toml")).unwrap();
    let plan = PackagePlan::from_manifest(&manifest);

    let runner = MockRunner::new();
    // 1. dpkg-query: only ca-certificates installed
    runner.push_ok(b"ca-certificates:installed\n");
    // 2. missing extrepos check: docker-ce, github-cli, mise
    runner.push_ok(b"docker-ce\ngithub-cli\nmise\n");
    // 3. bootstrap apt install
    runner.push_ok(b"");
    // 4-6. extrepo enable x3
    runner.push_ok(b"");
    runner.push_ok(b"");
    runner.push_ok(b"");
    // 7. apt-get update
    runner.push_ok(b"");
    // 8. apt-get install main
    runner.push_ok(b"");
    // 9. apt-mark manual
    runner.push_ok(b"");
    // 10. simulate upgrade
    runner.push_ok(b"Inst curl [8.0] (8.1 Debian)\n");
    // 11. apt-get upgrade -y
    runner.push_ok(b"");

    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    let report = debian::sync(&wsl, "mk", &plan, false).unwrap();

    assert_eq!(
        report.enabled_extrepos,
        vec!["docker-ce", "github-cli", "mise"]
    );
    assert_eq!(report.upgraded_packages, vec!["curl"]);

    for spec in runner.recorded() {
        assert_eq!(spec.program, "wsl.exe");
        assert!(spec.env.contains(&("WSL_UTF8".into(), "1".into())));
        let u_pos = spec.args.iter().position(|a| a == "-u").unwrap();
        assert_eq!(spec.args[u_pos + 1], "root");
    }
}

#[test]
fn wsl_boundary_separates_root_and_user_and_sets_utf8() {
    let runner = MockRunner::new();
    runner.push_ok(b""); // write_file root
    runner.push_status(42, b"", b""); // missing file -> None
    runner.push_ok(b"hello\n"); // read_file user

    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    wsl.write_file(
        FileOwner::Root,
        "mk",
        "/etc/wsl.conf",
        b"abc\n",
        Some("644"),
    )
    .unwrap();
    assert_eq!(
        wsl.read_file(FileOwner::User, "mk", "/home/mk/.missing")
            .unwrap(),
        None
    );
    assert_eq!(
        wsl.read_file(FileOwner::User, "mk", "/home/mk/.bashrc")
            .unwrap(),
        Some(b"hello\n".to_vec())
    );

    let recorded = runner.recorded();
    assert_eq!(recorded.len(), 3);
    for spec in &recorded {
        assert!(spec.env.contains(&("WSL_UTF8".into(), "1".into())));
        assert_eq!(spec.args[4], "--exec");
        assert!(!spec.args.iter().any(|a| a == "--"));
        assert!(!spec.args[7].contains('\n'));
    }
    assert!(recorded[0].args[7].contains("mode=\"${2:-644}\""));
    assert!(recorded[0].args[7].contains("trap 'rm -f \"${tmp-}\"' EXIT"));
    assert_eq!(recorded[0].args[3], "root");
    assert_eq!(recorded[0].stdin.as_deref(), Some(b"abc\n".as_slice()));
    assert_eq!(recorded[1].args[3], "mk");
    assert_eq!(recorded[2].args[3], "mk");

    // Default mode 644 is enforced even when mode = None.
    let runner_default_mode = MockRunner::new();
    runner_default_mode.push_ok(b"");
    let wsl_default = WslClient::new(&runner_default_mode, DEFAULT_DISTRO);
    wsl_default
        .write_file(FileOwner::User, "mk", "/home/mk/.bashrc", b"x\n", None)
        .unwrap();
    let rec_default = runner_default_mode.recorded();
    assert!(rec_default[0].args[7].contains("mode=\"${2:-644}\""));
    assert_eq!(rec_default[0].args.len(), 10); // sh -c <script> _ <path> (no empty mode arg)
}

#[test]
fn ssh_agent_configures_service_and_wsl_bridge() {
    let tmp = TempDir::new().unwrap();
    let platform = MockWindowsPlatform::new(WindowsDirs {
        user_profile: tmp.path().to_path_buf(),
        appdata: tmp.path().join("appdata"),
        local_appdata: tmp.path().join("local"),
    });

    let runner = MockRunner::new();
    // 1Password: winget list -> installed, ssh-add -l -> 1 key
    runner.push_ok(b"AgileBits.1Password");
    runner.push_ok(b"256 SHA256:abc key (ED25519)\n");

    let status =
        ssh_agent::configure_and_verify(SshAgentProvider::OnePassword, &runner, &platform).unwrap();
    assert_eq!(status, SshAgentStatus::Ready { key_count: 1 });
    // OS ssh-agent disabled to avoid pipe conflict
    assert_eq!(platform.service_calls(), vec![false]);

    // OpenSSH: OS ssh-agent enabled, ssh-add -l exits 1 -> NoKeysLoaded
    let runner_os = MockRunner::new();
    runner_os.push_status(1, b"", b"The agent has no identities.");
    let status_os =
        ssh_agent::configure_and_verify(SshAgentProvider::Openssh, &runner_os, &platform).unwrap();
    assert_eq!(status_os, SshAgentStatus::NoKeysLoaded);
    assert_eq!(platform.service_calls(), vec![false, true]);

    // Missing Named Pipe produces error
    platform.set_pipe_exists(false);
    let runner_err = MockRunner::new();
    let err = ssh_agent::configure_and_verify(SshAgentProvider::Openssh, &runner_err, &platform)
        .unwrap_err();
    assert!(err.to_string().contains("openssh-ssh-agent"));

    // WSL SSH bridge check
    let bridge_runner = MockRunner::new();
    bridge_runner.push_ok(b"");
    let wsl = WslClient::new(&bridge_runner, DEFAULT_DISTRO);
    WindowsSshExeBridge.verify(&wsl, "mk").unwrap();
    let recorded = bridge_runner.recorded();
    assert_eq!(recorded[0].args[3], "mk");
    assert!(recorded[0].env.contains(&("WSL_UTF8".into(), "1".into())));
}

#[test]
fn winget_handles_japanese_no_upgrade_output_and_not_applicable_exit_code() {
    let manifest = UserManifest::parse_str(
        r#"
[packages.windows]
extra = ["Microsoft.PowerToys"]
"#,
        Path::new("envium.toml"),
    )
    .unwrap();
    let plan = PackagePlan::from_manifest(&manifest);

    // Case 1: Japanese winget message mentioning package ID without upgrade columns -> up_to_date
    let jp_runner = MockRunner::new();
    jp_runner.push_ok(b"Git.Git");
    jp_runner.push_ok("Git.Git に利用可能なアップグレードは見つかりませんでした。".as_bytes());
    jp_runner.push_ok(b"Microsoft.PowerToys");
    jp_runner.push_ok("Microsoft.PowerToys  0.80.0  0.81.0  winget\n".as_bytes());
    jp_runner.push_status(-1_978_335_189, b"", b""); // 0x8A15002B no applicable update

    let report = winget::sync(&jp_runner, &plan.windows, false).unwrap();
    assert_eq!(report.up_to_date, vec!["Git.Git", "Microsoft.PowerToys"]);
    assert!(report.upgraded.is_empty());

    // winget::is_installed requires exact ID token on a stdout line.
    let list_runner = MockRunner::new();
    list_runner.push_ok(b"No installed package found matching input criteria.");
    assert!(!winget::is_installed(&list_runner, "Git.Git").unwrap());
}

#[test]
fn debian_extrepo_check_ignores_bare_legacy_sources_names() {
    let manifest = UserManifest::parse_str("", Path::new("envium.toml")).unwrap();
    let plan = PackagePlan::from_manifest(&manifest);

    let runner = MockRunner::new();
    runner.push_ok(b""); // dpkg-query
    runner.push_ok(b""); // missing extrepos
    runner.push_ok(b""); // apt-get simulate
    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    debian::sync(&wsl, "mk", &plan, true).unwrap();

    let recorded = runner.recorded();
    let extrepo_check_cmd = recorded[1].args.last().unwrap();
    assert!(extrepo_check_cmd.contains("extrepo_docker-ce.sources"));
    assert!(!extrepo_check_cmd.contains("/etc/apt/sources.list.d/docker-ce.sources"));
}

#[test]
fn debian_sync_updates_existing_extrepos_and_preserves_conffiles() {
    let manifest = UserManifest::parse_str("", Path::new("envium.toml")).unwrap();
    let plan = PackagePlan::from_manifest(&manifest);

    let runner = MockRunner::new();
    runner.push_ok(b""); // dpkg-query
    runner.push_ok(b""); // no missing extrepos -> update all 3 existing extrepos
    runner.push_ok(b""); // extrepo update docker-ce
    runner.push_ok(b""); // extrepo update github-cli
    runner.push_ok(b""); // extrepo update mise
    runner.push_ok(b""); // apt-get update
    runner.push_ok(b""); // apt-get install
    runner.push_ok(b""); // apt-mark manual
    runner.push_ok(b""); // simulate upgrade
    runner.push_ok(b""); // apt-get upgrade -y with force-conf*

    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    let report = debian::sync(&wsl, "mk", &plan, false).unwrap();
    assert_eq!(
        report.updated_extrepos,
        vec!["docker-ce", "github-cli", "mise"]
    );
    let cmds: Vec<&str> = runner
        .recorded()
        .iter()
        .map(|c| c.args.last().unwrap().as_str())
        .collect::<Vec<_>>()
        .into_iter()
        .map(|s| Box::leak(s.to_string().into_boxed_str()) as &str)
        .collect();
    assert!(cmds.iter().any(|c| c.contains("extrepo update docker-ce")));
    assert!(cmds
        .iter()
        .any(|c| c.contains("--force-confdef") && c.contains("--force-confold")));
}

#[test]
fn wsl_batch_file_state_parses_mode_hashes_symlinks_and_missing() {
    let runner = MockRunner::new();
    let hash_a = "a".repeat(64);
    runner.push_ok(format!("FILE 0755 {hash_a}\nSYMLINK\nMISSING\n").as_bytes());
    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    let map = wsl
        .batch_file_state(
            FileOwner::User,
            "mk",
            &["/home/mk/.bashrc", "/home/mk/.link", "/home/mk/.missing"],
        )
        .unwrap();
    assert_eq!(
        map["/home/mk/.bashrc"],
        RemoteFileState::Regular {
            sha256: hash_a,
            mode: "755".to_string()
        }
    );
    assert_eq!(map["/home/mk/.link"], RemoteFileState::Symlink);
    assert_eq!(map["/home/mk/.missing"], RemoteFileState::Missing);
    assert_eq!(runner.recorded().len(), 1);
}

#[test]
fn winget_handles_truncated_ids_carriage_returns_and_already_installed_codes() {
    let manifest = UserManifest::parse_str(
        r#"
[packages.windows]
extra = ["KeeperSecurity.KeeperDesktop", "Vendor.LongApplicationIdentifierName"]
"#,
        Path::new("envium.toml"),
    )
    .unwrap();
    let plan = PackagePlan::from_manifest(&manifest);

    let runner = MockRunner::new();
    // Git.Git: installed with carriage return spinner, no upgrade
    runner.push_ok(b"   - \r\nGit.Git 2.47.0 winget\n");
    runner.push_status(1, b"", b"");
    // KeeperSecurity.KeeperDesktop: truncated table output with Unicode ellipsis `…` -> detected as installed + upgrade available
    runner.push_ok("KeeperSecurity.KeeperD…  17.0  winget\n".as_bytes());
    runner.push_ok("KeeperSecurity.KeeperD…  17.0  17.1  winget\n".as_bytes());
    runner.push_ok(b""); // winget upgrade
                         // Vendor.LongApplicationIdentifierName: missing in `list`, but `install` exits 0x8A150061 (already installed)
    runner.push_status(1, b"", b"");
    runner.push_status(-1_978_335_135, b"", b"");

    let report = winget::sync(&runner, &plan.windows, false).unwrap();
    assert_eq!(report.upgraded, vec!["KeeperSecurity.KeeperDesktop"]);
    assert_eq!(
        report.up_to_date,
        vec!["Git.Git", "Vendor.LongApplicationIdentifierName"]
    );
}

#[test]
fn debian_sync_uses_dpkg_options_on_install_and_continues_on_extrepo_update_failure() {
    let manifest = UserManifest::parse_str("", Path::new("envium.toml")).unwrap();
    let plan = PackagePlan::from_manifest(&manifest);

    let runner = MockRunner::new();
    runner.push_ok(b"ca-certificates:installed\ngit:installed\n"); // curl & extrepo missing
    runner.push_ok(b"docker-ce\n"); // docker-ce missing; github-cli & mise already enabled
    runner.push_ok(b""); // bootstrap apt-get install
    runner.push_ok(b""); // extrepo enable docker-ce
    runner.push_status(1, b"", b"network glitch"); // extrepo update github-cli fails non-fatally
    runner.push_ok(b""); // extrepo update mise succeeds
    runner.push_ok(b""); // apt-get update
    runner.push_ok(b""); // main apt-get install
    runner.push_ok(b""); // apt-mark manual
    runner.push_ok(b""); // simulate upgrade
    runner.push_ok(b""); // apt-get upgrade -y

    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    let report = debian::sync(&wsl, "mk", &plan, false).unwrap();
    assert_eq!(report.failed_extrepo_updates, vec!["github-cli"]);
    assert_eq!(report.updated_extrepos, vec!["mise"]);

    let recorded = runner.recorded();
    let bootstrap_cmd = recorded[2].args.last().unwrap();
    let main_install_cmd = recorded[7].args.last().unwrap();
    assert!(bootstrap_cmd.contains("--force-confdef") && bootstrap_cmd.contains("--force-confold"));
    assert!(
        main_install_cmd.contains("--force-confdef")
            && main_install_cmd.contains("--force-confold")
    );
}

#[test]
fn wsl_merge_wsl_conf_and_windows_path_helper_preserve_existing_entries() {
    let empty_conf = merge_wsl_conf(None, "mk");
    assert_eq!(
        empty_conf,
        "# Managed by Envium.\n\n[boot]\nsystemd=true\n\n[user]\ndefault=mk\n"
    );
    assert_eq!(merge_wsl_conf(Some(&empty_conf), "mk"), empty_conf);

    let custom = "[automount]\nenabled=true\n\n[boot]\nsystemd=false\nprotectBinfmt=true\n\n[interop]\nappendWindowsPath=false\n";
    let merged = merge_wsl_conf(Some(custom), "mk");
    assert!(merged.contains("[automount]\nenabled=true"));
    assert!(merged.contains("[boot]\nsystemd=true\nprotectBinfmt=true"));
    assert!(merged.contains("[interop]\nappendWindowsPath=false"));
    assert!(merged.contains("[user]\ndefault=mk"));

    assert_eq!(
        append_windows_path_entry("", r"C:\Users\mk\.envium\bin"),
        Some(r"C:\Users\mk\.envium\bin".to_string())
    );
    assert_eq!(
        append_windows_path_entry(
            r"C:\Windows\System32;c:\users\mk\.envium\bin\",
            r"C:\Users\mk\.envium\bin"
        ),
        None
    );
    assert_eq!(
        append_windows_path_entry(r"C:\Windows\System32", r"C:\Users\mk\.envium\bin"),
        Some(r"C:\Windows\System32;C:\Users\mk\.envium\bin".to_string())
    );
}
