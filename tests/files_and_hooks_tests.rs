use std::collections::HashSet;
use std::fs;
use std::path::Path;

use envium::files::{
    apply_files, apply_line_ending, atomic_write_file, prune_old_backups, resolve_entries,
    resolve_sync_dirs, DestLocation, FileChangeAction,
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
    check_runner
        .push_ok(b"FILE 644 0000000000000000000000000000000000000000000000000000000000000000\n"); // batch_file_state
    check_runner.push_ok(b"old wsl content\n"); // read_file for debian/home/.bashrc
    let wsl_check = WslClient::new(&check_runner, DEFAULT_DISTRO);
    let check_report = apply_files(&paths, &entries, &[], &wsl_check, "mk", true).unwrap();
    assert_eq!(check_report.updated.len(), 2);
    assert_eq!(check_report.diffs[0].action, FileChangeAction::Update);
    assert!(check_report.backups.is_empty());
    assert_eq!(
        fs::read_to_string(&win_dest).unwrap(),
        "old win content\r\n"
    );
    assert_eq!(check_runner.recorded().len(), 2);

    // Second: real apply writes CRLF to Windows, LF via stdin to WSL, and backs up both.
    let runner = MockRunner::new();
    runner.push_ok(b"FILE 644 0000000000000000000000000000000000000000000000000000000000000000\n"); // batch_file_state
    runner.push_ok(b"old wsl content\n"); // read_file for debian/home/.bashrc
    runner.push_ok(b""); // write_file for debian/home/.bashrc
    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    let report = apply_files(&paths, &entries, &[], &wsl, "mk", false).unwrap();

    assert_eq!(report.updated.len(), 2);
    assert_eq!(report.backups.len(), 2);
    assert!(report.backups.iter().all(|b| b.is_file()));
    assert_eq!(
        fs::read(&win_dest).unwrap(),
        b"[experimental]\r\nsparseVhd=true\r\n"
    );

    let recorded = runner.recorded();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[2].stdin.as_deref(), Some(b"echo new\n".as_slice()));
}

#[test]
fn apply_skips_unchanged_by_sha256() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_dirs(&tmp);

    let win_src = paths.repo_dir.join("windows/home/.wslconfig");
    fs::create_dir_all(win_src.parent().unwrap()).unwrap();
    fs::write(&win_src, "same\n").unwrap();
    fs::write(win_dirs.user_profile.join(".wslconfig"), "same\r\n").unwrap();

    let deb_src = paths.repo_dir.join("debian/home/.bashrc");
    fs::create_dir_all(deb_src.parent().unwrap()).unwrap();
    fs::write(&deb_src, "echo same\n").unwrap();
    let expected_deb_hash = envium::files::sha256_hex(b"echo same\n");

    let manifest = UserManifest::parse_str("", Path::new("envium.toml")).unwrap();
    let entries = resolve_entries(&paths.repo_dir, &manifest, &win_dirs, "mk").unwrap();
    let runner = MockRunner::new();
    runner.push_ok(format!("FILE 644 {expected_deb_hash}\n").as_bytes()); // batch_file_state matches
    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    let report = apply_files(&paths, &entries, &[], &wsl, "mk", false).unwrap();

    assert_eq!(report.unchanged, 2);
    assert!(report.created.is_empty());
    assert!(report.updated.is_empty());
    assert!(report.backups.is_empty());
    // Unchanged Debian file must NOT invoke read_file; only 1 batch_file_state call happens.
    assert_eq!(runner.recorded().len(), 1);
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

#[test]
fn rejects_relative_windows_dest_and_captures_hook_stdout_and_binary_diff() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_dirs(&tmp);

    let custom_src = paths.repo_dir.join("files/blob.bin");
    fs::create_dir_all(custom_src.parent().unwrap()).unwrap();
    fs::write(&custom_src, b"\x00\x01\xffnew").unwrap();

    let bad_manifest = UserManifest::parse_str(
        r#"
[[files]]
src = "files/blob.bin"
target = "windows"
dest = "relative/path.bin"
"#,
        Path::new("envium.toml"),
    )
    .unwrap();
    let err = resolve_entries(&paths.repo_dir, &bad_manifest, &win_dirs, "mk").unwrap_err();
    assert!(err.to_string().contains("Windows dest must be absolute"));

    // Windows drive-letter absolute path passes validation without modifying filesystem.
    let win_abs_manifest = UserManifest::parse_str(
        r#"
[[files]]
src = "files/blob.bin"
target = "windows"
dest = "C:/Users/mk/abs.bin"
"#,
        Path::new("envium.toml"),
    )
    .unwrap();
    let abs_entries = resolve_entries(&paths.repo_dir, &win_abs_manifest, &win_dirs, "mk").unwrap();
    assert_eq!(abs_entries.len(), 1);

    // Binary diff test via %APPDATA% (portable across Linux and Windows test hosts)
    let abs_dest = win_dirs.appdata.join("App").join("blob.bin");
    fs::create_dir_all(abs_dest.parent().unwrap()).unwrap();
    fs::write(&abs_dest, b"\x00old").unwrap();

    let abs_manifest = UserManifest::parse_str(
        r#"
[[files]]
src = "files/blob.bin"
target = "windows"
dest = "%APPDATA%/App/blob.bin"
"#,
        Path::new("envium.toml"),
    )
    .unwrap();
    let entries = resolve_entries(&paths.repo_dir, &abs_manifest, &win_dirs, "mk").unwrap();
    let runner = MockRunner::new();
    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    let rep = apply_files(&paths, &entries, &[], &wsl, "mk", true).unwrap();
    assert_eq!(rep.diffs.len(), 1);
    assert!(rep.diffs[0].unified_diff.contains("binary file changed"));

    // Hook stdout capture
    let hook = HookSpec {
        name: "emit-msg".into(),
        target: FileTarget::Debian,
        user: FileOwner::User,
        when: HookWhen::Always,
        watch: vec![],
        command: "echo hello".into(),
    };
    let hook_runner = MockRunner::new();
    hook_runner.push_ok(b"installed fonts\n");
    let wsl_h = WslClient::new(&hook_runner, DEFAULT_DISTRO);
    let h_rep = run_hooks(
        &[hook],
        &HashSet::new(),
        tmp.path(),
        &hook_runner,
        &wsl_h,
        "mk",
        false,
    )
    .unwrap();
    assert_eq!(
        h_rep.outputs,
        vec![("emit-msg".to_string(), "installed fonts\n".to_string())]
    );
}

#[test]
fn sync_dirs_prunes_unmanaged_files_on_windows_and_debian_with_backup() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_dirs(&tmp);

    // Windows sync_dir with 1 managed file + 1 stale nested file
    let win_plugin_dir = paths.repo_dir.join("windows/appdata/Zed/themes");
    fs::create_dir_all(&win_plugin_dir).unwrap();
    fs::write(win_plugin_dir.join("keep.json"), "{}\n").unwrap();

    let win_dest_root = win_dirs.appdata.join("Zed").join("themes");
    fs::create_dir_all(win_dest_root.join("stale_dir")).unwrap();
    fs::write(win_dest_root.join("keep.json"), "{}\r\n").unwrap();
    fs::write(win_dest_root.join("stale_dir/old.json"), "stale\n").unwrap();

    // Debian sync_dir with 1 managed file + 1 stale file
    let deb_plugin_dir = paths
        .repo_dir
        .join("debian/home/.gemini/config/plugins/env-core");
    fs::create_dir_all(&deb_plugin_dir).unwrap();
    fs::write(deb_plugin_dir.join("plugin.json"), "{}\n").unwrap();

    let manifest = UserManifest::parse_str(
        r#"
[[sync_dirs]]
src = "windows/appdata/Zed/themes"

[[sync_dirs]]
src = "debian/home/.gemini/config/plugins/env-core"
"#,
        Path::new("envium.toml"),
    )
    .unwrap();

    let entries = resolve_entries(&paths.repo_dir, &manifest, &win_dirs, "mk").unwrap();
    let sync_dirs = resolve_sync_dirs(&paths.repo_dir, &manifest, &win_dirs, "mk").unwrap();
    assert_eq!(sync_dirs.len(), 2);

    // Refuses bare root directories in [[sync_dirs]].
    let root_sync = UserManifest::parse_str(
        r#"
[[sync_dirs]]
src = "debian/home"
"#,
        Path::new("envium.toml"),
    )
    .unwrap();
    assert!(resolve_sync_dirs(&paths.repo_dir, &root_sync, &win_dirs, "mk").is_err());

    let deb_hash = envium::files::sha256_hex(b"{}\n");

    // 1. --check lists both deleted files without modifying disk
    let check_runner = MockRunner::new();
    check_runner.push_ok(format!("FILE 644 {deb_hash}\n").as_bytes()); // batch_file_state
    check_runner.push_ok(
        b"/home/mk/.gemini/config/plugins/env-core/old/stale.sh\n/home/mk/.gemini/config/plugins/env-core/plugin.json\n",
    ); // list_files
    check_runner.push_ok(b"old-script\n"); // read_file for diff
    let wsl_check = WslClient::new(&check_runner, DEFAULT_DISTRO);
    let check_rep = apply_files(&paths, &entries, &sync_dirs, &wsl_check, "mk", true).unwrap();
    assert_eq!(check_rep.deleted.len(), 2);
    assert!(check_rep
        .diffs
        .iter()
        .any(|d| d.action == FileChangeAction::Delete));
    assert!(win_dest_root.join("stale_dir/old.json").is_file());
    assert!(check_rep.backups.is_empty());

    // 2. Real apply backs up both, deletes stale Windows file + empty dir, and invokes WSL delete
    let apply_runner = MockRunner::new();
    apply_runner.push_ok(format!("FILE 644 {deb_hash}\n").as_bytes()); // batch_file_state
    apply_runner.push_ok(
        b"/home/mk/.gemini/config/plugins/env-core/old/stale.sh\n/home/mk/.gemini/config/plugins/env-core/plugin.json\n",
    ); // list_files
    apply_runner.push_ok(b"old-script\n"); // read_file for backup
    apply_runner.push_ok(b""); // delete_file_and_prune_empty_dirs
    let wsl_apply = WslClient::new(&apply_runner, DEFAULT_DISTRO);
    let apply_rep = apply_files(&paths, &entries, &sync_dirs, &wsl_apply, "mk", false).unwrap();

    assert_eq!(apply_rep.deleted.len(), 2);
    assert_eq!(apply_rep.backups.len(), 2);
    assert!(apply_rep.backups.iter().all(|b| b.is_file()));
    assert!(!win_dest_root.join("stale_dir").exists());
    assert!(win_dest_root.join("keep.json").is_file());
}

#[test]
fn prune_old_backups_keeps_ten_newest_generations() {
    let tmp = TempDir::new().unwrap();
    let backups_dir = tmp.path().join("backups");
    fs::create_dir_all(&backups_dir).unwrap();
    for i in 1..=13 {
        let dir = backups_dir.join(format!("20261207-0000{i:02}-000"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("file.txt"), format!("{i}")).unwrap();
    }
    let removed = prune_old_backups(&backups_dir, 10).unwrap();
    assert_eq!(removed, 3);
    assert!(!backups_dir.join("20261207-000001-000").exists());
    assert!(!backups_dir.join("20261207-000003-000").exists());
    assert!(backups_dir.join("20261207-000004-000").is_dir());
    assert!(backups_dir.join("20261207-000013-000").is_dir());
}

#[test]
fn atomic_write_file_creates_and_overwrites_existing_file() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("dir/file.txt");
    atomic_write_file(&target, b"v1").unwrap();
    atomic_write_file(&target, b"v2").unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"v2");
}

#[cfg(unix)]
#[test]
fn atomic_write_file_rejects_symlink_parent_and_replaces_symlink_dest() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let real_dir = tmp.path().join("real_dir");
    fs::create_dir_all(&real_dir).unwrap();
    let link_dir = tmp.path().join("link_dir");
    symlink(&real_dir, &link_dir).unwrap();
    let err = atomic_write_file(&link_dir.join("evil.txt"), b"x").unwrap_err();
    assert!(err.to_string().contains("symlinked parent directory"));

    let real_file = tmp.path().join("real_file.txt");
    fs::write(&real_file, b"untouched").unwrap();
    let link_dest = tmp.path().join("dest_link.txt");
    symlink(&real_file, &link_dest).unwrap();
    atomic_write_file(&link_dest, b"replaced").unwrap();
    assert!(!fs::symlink_metadata(&link_dest)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&link_dest).unwrap(), b"replaced");
    assert_eq!(fs::read(&real_file).unwrap(), b"untouched");
}

#[test]
fn apply_detects_mode_drift_and_rejects_duplicate_dest_and_overwrites_readonly() {
    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_dirs(&tmp);

    // 1. Duplicate resolved destination is rejected (convention vs [[files]]).
    let f1 = paths.repo_dir.join("debian/home/.bashrc");
    let f2 = paths.repo_dir.join("extra/alt_bashrc");
    fs::create_dir_all(f1.parent().unwrap()).unwrap();
    fs::create_dir_all(f2.parent().unwrap()).unwrap();
    fs::write(&f1, "echo 1\n").unwrap();
    fs::write(&f2, "echo 2\n").unwrap();
    let conflict_manifest = UserManifest::parse_str(
        r#"
[[files]]
src = "extra/alt_bashrc"
target = "debian"
dest = "~/.bashrc"
"#,
        Path::new("envium.toml"),
    )
    .unwrap();
    let conflict_err =
        resolve_entries(&paths.repo_dir, &conflict_manifest, &win_dirs, "mk").unwrap_err();
    assert!(conflict_err.to_string().contains("conflicting destination"));

    // 2. Debian mode drift (0644 -> 0755) is detected and re-written even when SHA-256 matches.
    fs::remove_file(&f2).unwrap();
    let script_src = paths.repo_dir.join("debian/home/.local/bin/tool.sh");
    fs::create_dir_all(script_src.parent().unwrap()).unwrap();
    fs::write(&script_src, "#!/bin/sh\necho ok\n").unwrap();
    let script_hash = envium::files::sha256_hex(b"#!/bin/sh\necho ok\n");
    let bash_hash = envium::files::sha256_hex(b"echo 1\n");

    let mode_manifest = UserManifest::parse_str(
        r#"
[[files]]
src = "debian/home/.local/bin/tool.sh"
target = "debian"
dest = "~/.local/bin/tool.sh"
mode = "0755"
"#,
        Path::new("envium.toml"),
    )
    .unwrap();
    let mode_entries = resolve_entries(&paths.repo_dir, &mode_manifest, &win_dirs, "mk").unwrap();
    let runner = MockRunner::new();
    runner.push_ok(format!("FILE 644 {bash_hash}\nFILE 644 {script_hash}\n").as_bytes());
    runner.push_ok(b""); // write_file only for tool.sh with updated mode
    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    let rep = apply_files(&paths, &mode_entries, &[], &wsl, "mk", false).unwrap();
    assert_eq!(rep.unchanged, 1);
    assert_eq!(rep.updated, vec!["Debian:/home/mk/.local/bin/tool.sh"]);
    assert!(rep.backups.is_empty()); // content unchanged -> no redundant backup
    assert!(rep.diffs[0]
        .unified_diff
        .contains("permissions changed: 644 -> 755"));
    assert_eq!(runner.recorded().len(), 2);

    // 3. atomic_write_file overwrites read-only destination files cleanly.
    let ro_path = tmp.path().join("readonly/item.txt");
    atomic_write_file(&ro_path, b"first").unwrap();
    let mut perms = fs::metadata(&ro_path).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&ro_path, perms).unwrap();
    atomic_write_file(&ro_path, b"second").unwrap();
    assert_eq!(fs::read(&ro_path).unwrap(), b"second");

    // 4. Hook error message falls back to stdout when stderr is empty.
    let fail_runner = MockRunner::new();
    fail_runner.push_status(1, b"stdout failure detail\n", b"");
    let wsl_fail = WslClient::new(&fail_runner, DEFAULT_DISTRO);
    let fail_hook = HookSpec {
        name: "stdout-fail".into(),
        target: FileTarget::Debian,
        user: FileOwner::User,
        when: HookWhen::Always,
        watch: vec![],
        command: "false".into(),
    };
    let hook_err = run_hooks(
        &[fail_hook],
        &HashSet::new(),
        tmp.path(),
        &fail_runner,
        &wsl_fail,
        "mk",
        false,
    )
    .unwrap_err();
    assert!(hook_err.to_string().contains("stdout failure detail"));
}

#[cfg(unix)]
#[test]
fn windows_apply_replaces_symlink_dest_even_when_content_matches() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let (paths, win_dirs) = setup_dirs(&tmp);
    let win_src = paths.repo_dir.join("windows/home/.wslconfig");
    fs::create_dir_all(win_src.parent().unwrap()).unwrap();
    fs::write(&win_src, "same\n").unwrap();

    let outside = tmp.path().join("outside.txt");
    fs::write(&outside, "same\r\n").unwrap();
    let dest = win_dirs.user_profile.join(".wslconfig");
    symlink(&outside, &dest).unwrap();

    let manifest = UserManifest::parse_str("", Path::new("envium.toml")).unwrap();
    let entries = resolve_entries(&paths.repo_dir, &manifest, &win_dirs, "mk").unwrap();
    let runner = MockRunner::new();
    let wsl = WslClient::new(&runner, DEFAULT_DISTRO);
    let rep = apply_files(&paths, &entries, &[], &wsl, "mk", false).unwrap();

    assert_eq!(rep.updated.len(), 1);
    assert_eq!(rep.unchanged, 0);
    assert!(!fs::symlink_metadata(&dest)
        .unwrap()
        .file_type()
        .is_symlink());
}
