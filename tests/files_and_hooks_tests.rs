use std::collections::HashSet;
use std::fs;
use std::path::Path;

use envium::files::{
    apply_files, apply_line_ending, resolve_entries, DestLocation, FileChangeAction,
};
use envium::hooks::{run_hooks, should_run_hook};
use envium::manifest::{FileOwner, FileTarget, HookSpec, HookWhen, LineEnding, UserManifest};
use envium::paths::{EnviumPaths, WindowsDirs};
use envium::runner::MockRunner;
use envium::wsl::{WslClient, DEFAULT_DISTRO};
use tempfile::TempDir;

fn setup_dirs(tmp: &TempDir) -> (EnviumPaths, WindowsDirs) {
    let win_home = tmp.path().join("win_home");
    let appdata = win_home.join("AppData").join("Roaming");
    let local_appdata = win_home.join("AppData").join("Local");
    fs::create_dir_all(&appdata).unwrap();
    fs::create_dir_all(&local_appdata).unwrap();
    let paths = EnviumPaths::from_home(&win_home);
    paths.ensure_dirs().unwrap();
    fs::create_dir_all(&paths.repo_dir).unwrap();
    (
        paths,
        WindowsDirs {
            user_profile: win_home,
            appdata,
            local_appdata,
        },
    )
}

#[test]
fn resolves_all_convention_prefixes_and_explicit_override() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_dirs(&tmp);

    let files = [
        ("debian/home/.bashrc", "echo hi\n"),
        ("debian/etc/wsl.conf", "[boot]\nsystemd=true\n"),
        (
            "windows/home/.wslconfig",
            "[experimental]\nsparseVhd=true\n",
        ),
        ("windows/appdata/Zed/settings.json", "{}\n"),
        ("windows/localappdata/App/state.txt", "ok\n"),
        ("debian/home/.local/bin/run.sh", "#!/bin/sh\necho ok\n"),
    ];
    for (rel, content) in files {
        let p = paths.repo_dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    let manifest = UserManifest::parse_str(
        r#"
[[files]]
src = "debian/home/.local/bin/run.sh"
target = "debian"
dest = "~/.local/bin/custom.sh"
mode = "755"
"#,
        Path::new("envium.toml"),
    )
    .unwrap();

    let resolved = resolve_entries(&paths.repo_dir, &manifest, &win_dirs, "mk").unwrap();
    assert_eq!(resolved.len(), 6);

    let etc = resolved
        .iter()
        .find(|e| e.src_rel == "debian/etc/wsl.conf")
        .unwrap();
    assert_eq!(etc.owner, FileOwner::Root);
    assert_eq!(etc.dest, DestLocation::Debian("/etc/wsl.conf".into()));
    assert_eq!(etc.line_ending, LineEnding::Lf);

    let win_home_file = resolved
        .iter()
        .find(|e| e.src_rel == "windows/home/.wslconfig")
        .unwrap();
    assert_eq!(win_home_file.line_ending, LineEnding::Crlf);
    assert_eq!(
        win_home_file.dest,
        DestLocation::Windows(win_dirs.user_profile.join(".wslconfig"))
    );

    let custom = resolved
        .iter()
        .find(|e| e.src_rel == "debian/home/.local/bin/run.sh")
        .unwrap();
    assert_eq!(
        custom.dest,
        DestLocation::Debian("/home/mk/.local/bin/custom.sh".into())
    );
    assert_eq!(custom.mode.as_deref(), Some("755"));
}

#[test]
fn rejects_unmapped_file_under_debian_or_windows() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_dirs(&tmp);
    let bad = paths.repo_dir.join("debian/unknown/foo.txt");
    fs::create_dir_all(bad.parent().unwrap()).unwrap();
    fs::write(bad, "x").unwrap();

    let manifest = UserManifest::parse_str("", Path::new("envium.toml")).unwrap();
    let err = resolve_entries(&paths.repo_dir, &manifest, &win_dirs, "mk").unwrap_err();
    assert!(err.to_string().contains("unmapped file"));
}

#[test]
fn line_ending_conversion_preserves_binary_and_raw() {
    assert_eq!(apply_line_ending(b"a\r\nb\n", LineEnding::Lf), b"a\nb\n");
    assert_eq!(
        apply_line_ending(b"a\nb\r\n", LineEnding::Crlf),
        b"a\r\nb\r\n"
    );
    let bin = b"\x00\x01\n\r\n";
    assert_eq!(apply_line_ending(bin, LineEnding::Crlf), bin);
    assert_eq!(apply_line_ending(b"a\nb\n", LineEnding::Raw), b"a\nb\n");
}

#[test]
fn apply_creates_backups_for_windows_and_wsl_and_check_is_readonly() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_dirs(&tmp);

    let win_src = paths.repo_dir.join("windows/home/.wslconfig");
    fs::create_dir_all(win_src.parent().unwrap()).unwrap();
    fs::write(&win_src, "[experimental]\nsparseVhd=true\n").unwrap();

    let deb_src = paths.repo_dir.join("debian/home/.bashrc");
    fs::create_dir_all(deb_src.parent().unwrap()).unwrap();
    fs::write(&deb_src, "echo new\n").unwrap();

    // Pre-existing Windows file with different content
    let win_dest = win_dirs.user_profile.join(".wslconfig");
    fs::write(&win_dest, "old win content\r\n").unwrap();

    let manifest = UserManifest::parse_str("", Path::new("envium.toml")).unwrap();
    let entries = resolve_entries(&paths.repo_dir, &manifest, &win_dirs, "mk").unwrap();

    // First: --check mode must NOT modify files or create backups.
    let check_runner = MockRunner::new();
    check_runner.push_ok(b"old wsl content\n"); // read_file for debian/home/.bashrc
    let wsl_check = WslClient::new(&check_runner, DEFAULT_DISTRO);
    let check_report = apply_files(&paths, &entries, &wsl_check, "mk", true).unwrap();
    assert_eq!(check_report.updated.len(), 2);
    assert_eq!(check_report.diffs[0].action, FileChangeAction::Update);
    assert!(check_report.backups.is_empty());
    assert_eq!(
        fs::read_to_string(&win_dest).unwrap(),
        "old win content\r\n"
    );
    assert_eq!(check_runner.recorded().len(), 1);

    // Second: real apply writes CRLF to Windows, LF via stdin to WSL, and backs up both.
    let runner = MockRunner::new();
    runner.push_ok(b"old wsl content\n"); // read_file for debian/home/.bashrc
    runner.push_ok(b""); // write_file for debian/home/.bashrc
    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    let report = apply_files(&paths, &entries, &wsl, "mk", false).unwrap();

    assert_eq!(report.updated.len(), 2);
    assert_eq!(report.backups.len(), 2);
    assert!(report.backups.iter().all(|b| b.is_file()));
    assert_eq!(
        fs::read(&win_dest).unwrap(),
        b"[experimental]\r\nsparseVhd=true\r\n"
    );

    let recorded = runner.recorded();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[1].stdin.as_deref(), Some(b"echo new\n".as_slice()));
}

#[test]
fn apply_skips_unchanged_by_sha256() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_dirs(&tmp);

    let win_src = paths.repo_dir.join("windows/home/.wslconfig");
    fs::create_dir_all(win_src.parent().unwrap()).unwrap();
    fs::write(&win_src, "same\n").unwrap();
    fs::write(win_dirs.user_profile.join(".wslconfig"), "same\r\n").unwrap();

    let manifest = UserManifest::parse_str("", Path::new("envium.toml")).unwrap();
    let entries = resolve_entries(&paths.repo_dir, &manifest, &win_dirs, "mk").unwrap();
    let runner = MockRunner::new();
    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    let report = apply_files(&paths, &entries, &wsl, "mk", false).unwrap();

    assert_eq!(report.unchanged, 1);
    assert!(report.created.is_empty());
    assert!(report.updated.is_empty());
    assert!(report.backups.is_empty());
}

#[test]
fn hooks_evaluate_watch_and_fail_fast() {
    let hook_always = HookSpec {
        name: "always-hook".into(),
        target: FileTarget::Debian,
        user: FileOwner::User,
        when: HookWhen::Always,
        watch: vec![],
        command: "echo always".into(),
    };
    let hook_watched = HookSpec {
        name: "watched-hook".into(),
        target: FileTarget::Debian,
        user: FileOwner::User,
        when: HookWhen::OnChange,
        watch: vec!["debian/home/.bashrc".into()],
        command: "bash -n ~/.bashrc".into(),
    };
    let hook_win = HookSpec {
        name: "win-hook".into(),
        target: FileTarget::Windows,
        user: FileOwner::User,
        when: HookWhen::OnChange,
        watch: vec![],
        command: "Write-Output ok".into(),
    };

    let empty = HashSet::new();
    assert!(should_run_hook(&hook_always, &empty));
    assert!(!should_run_hook(&hook_watched, &empty));
    assert!(!should_run_hook(&hook_win, &empty));

    let mut changed = HashSet::new();
    changed.insert("debian/home/.bashrc".to_string());
    assert!(should_run_hook(&hook_watched, &changed));
    assert!(should_run_hook(&hook_win, &changed));

    let tmp = TempDir::new().unwrap();
    // --check skips execution
    let check_runner = MockRunner::new();
    let wsl_check = WslClient::new(&check_runner, DEFAULT_DISTRO);
    let check_rep = run_hooks(
        &[hook_always.clone(), hook_watched.clone()],
        &empty,
        tmp.path(),
        &check_runner,
        &wsl_check,
        "mk",
        true,
    )
    .unwrap();
    assert_eq!(check_rep.planned, vec!["always-hook"]);
    assert_eq!(check_rep.skipped, vec!["watched-hook"]);
    assert!(check_runner.recorded().is_empty());

    // Fail-fast on non-zero exit
    let fail_runner = MockRunner::new();
    fail_runner.push_status(2, b"", b"syntax error");
    let wsl_fail = WslClient::new(&fail_runner, DEFAULT_DISTRO);
    let err = run_hooks(
        &[hook_watched, hook_win.clone()],
        &changed,
        tmp.path(),
        &fail_runner,
        &wsl_fail,
        "mk",
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("watched-hook"));
    assert_eq!(fail_runner.recorded().len(), 1);

    // Windows hook sets -ExecutionPolicy Bypass and repo_dir as cwd
    let win_runner = MockRunner::new();
    win_runner.push_ok(b"");
    let wsl_win = WslClient::new(&win_runner, DEFAULT_DISTRO);
    let win_rep = run_hooks(
        &[hook_win],
        &changed,
        tmp.path(),
        &win_runner,
        &wsl_win,
        "mk",
        false,
    )
    .unwrap();
    assert_eq!(win_rep.executed, vec!["win-hook"]);
    let win_calls = win_runner.recorded();
    assert_eq!(win_calls.len(), 1);
    assert_eq!(win_calls[0].program, "powershell.exe");
    assert!(win_calls[0]
        .args
        .windows(2)
        .any(|w| w == ["-ExecutionPolicy", "Bypass"]));
    assert_eq!(win_calls[0].cwd.as_deref(), Some(tmp.path()));
}

#[test]
fn explicit_windows_env_vars_are_case_insensitive_and_hooks_support_dir_watch() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_dirs(&tmp);

    let custom_src = paths.repo_dir.join("files/test.json");
    fs::create_dir_all(custom_src.parent().unwrap()).unwrap();
    fs::write(&custom_src, "{}\n").unwrap();

    let manifest = UserManifest::parse_str(
        r#"
[[files]]
src = "files/test.json"
target = "windows"
dest = "%AppData%/Zed/test.json"
"#,
        Path::new("envium.toml"),
    )
    .unwrap();

    let entries = resolve_entries(&paths.repo_dir, &manifest, &win_dirs, "mk").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].dest,
        DestLocation::Windows(win_dirs.appdata.join("Zed").join("test.json"))
    );

    let dir_hook = HookSpec {
        name: "dir-watch".into(),
        target: FileTarget::Debian,
        user: FileOwner::User,
        when: HookWhen::OnChange,
        watch: vec!["debian/home/.config/".into()],
        command: "echo changed".into(),
    };
    let mut changed = HashSet::new();
    changed.insert("debian/home/.config/git/config".to_string());
    assert!(should_run_hook(&dir_hook, &changed));

    let mut unrelated = HashSet::new();
    unrelated.insert("debian/home/.bashrc".to_string());
    assert!(!should_run_hook(&dir_hook, &unrelated));
}
