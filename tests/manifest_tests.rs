use std::path::Path;

use envium::manifest::{
    Browser, Editor, FileOwner, FileTarget, HookWhen, PasswordManager, UserManifest,
};

#[test]
fn parses_sample_and_mk_envium_manifest() {
    let sample = r#"
[apps]
password_manager = "1password"
editor = "zed"
browser = "chrome"

[packages.windows]
extra = [
  { id = "Google.Antigravity", self_updating = true },
]

[packages.debian]
extrepos = []
apt = ["bash-completion", "jq"]

[[hooks]]
name = "validate-bashrc"
target = "debian"
user = "user"
when = "on-change"
watch = ["debian/home/.bashrc"]
command = "bash -n ~/.bashrc"
"#;
    let parsed_sample = UserManifest::parse_str(sample, Path::new("envium.toml")).unwrap();
    assert_eq!(
        parsed_sample.apps.password_manager,
        PasswordManager::OnePassword
    );
    assert_eq!(parsed_sample.apps.editor, Editor::Zed);
    assert_eq!(parsed_sample.apps.browser, Browser::Chrome);
    assert_eq!(parsed_sample.hooks.len(), 1);
    assert_eq!(parsed_sample.hooks[0].when, HookWhen::OnChange);
    assert_eq!(parsed_sample.hooks[0].target, FileTarget::Debian);
    assert_eq!(parsed_sample.hooks[0].user, FileOwner::User);

    for repo_dir in [Path::new("../mk.envium"), Path::new("/mk.envium")] {
        let manifest_path = repo_dir.join("envium.toml");
        if manifest_path.exists() {
            let manifest =
                UserManifest::load(&manifest_path).expect("mk.envium/envium.toml should be valid");
            assert_eq!(manifest.apps.password_manager, PasswordManager::OnePassword);
            assert_eq!(manifest.apps.editor, Editor::Zed);
            assert_eq!(manifest.apps.browser, Browser::Chrome);

            let win_ids: Vec<&str> = manifest
                .packages
                .windows
                .extra
                .iter()
                .map(|p| p.id())
                .collect();
            assert_eq!(win_ids, vec!["Google.Antigravity", "Rustlang.Rustup"]);
            assert_eq!(
                manifest.packages.debian.apt,
                vec!["bash-completion", "jq", "python3"]
            );
            assert_eq!(manifest.hooks.len(), 4);
            assert_eq!(manifest.sync_dirs.len(), 2);
            assert_eq!(
                manifest
                    .sync_dirs
                    .iter()
                    .map(|s| s.src.as_str())
                    .collect::<Vec<_>>(),
                vec![
                    "debian/home/.gemini/config/plugins/env-core",
                    "debian/home/.gemini/config/plugins/env-learning",
                ]
            );
            assert!(manifest.hooks.iter().all(|h| h.when == HookWhen::OnChange));

            let win_dirs = envium::paths::WindowsDirs {
                user_profile: std::path::PathBuf::from("C:/Users/mk"),
                appdata: std::path::PathBuf::from("C:/Users/mk/AppData/Roaming"),
                local_appdata: std::path::PathBuf::from("C:/Users/mk/AppData/Local"),
            };
            let entries =
                envium::files::resolve_entries(repo_dir, &manifest, &win_dirs, "mk").unwrap();
            let srcs: Vec<&str> = entries.iter().map(|e| e.src_rel.as_str()).collect();
            for expected in [
                "debian/home/.bash_profile",
                "debian/home/.bashrc",
                "debian/home/.config/gh/config.yml",
                "debian/home/.config/git/allowed_signers",
                "debian/home/.config/git/attributes",
                "debian/home/.config/git/config",
                "debian/home/.config/git/ignore",
                "debian/home/.config/mise/config.toml",
                "debian/home/.gemini/config/plugins/env-core/hooks.json",
                "debian/home/.gemini/config/plugins/env-core/hooks/guard-command.sh",
                "debian/home/.gemini/config/plugins/env-core/hooks/guard-file.sh",
                "debian/home/.gemini/config/plugins/env-core/plugin.json",
                "debian/home/.gemini/config/plugins/env-learning/plugin.json",
                "windows/appdata/Zed/keymap.json",
                "windows/appdata/Zed/settings.json",
                "windows/home/.wslconfig",
            ] {
                assert!(
                    srcs.contains(&expected),
                    "missing resolved entry `{expected}`"
                );
            }
            assert!(!srcs.iter().any(|s| s.starts_with("scripts/")));
        }
    }
}

#[test]
fn rejects_unknown_fields() {
    let raw = r#"
[apps]
password_manager = "1password"
unknown_slot = "oops"
"#;
    let err = UserManifest::parse_str(raw, Path::new("envium.toml")).unwrap_err();
    assert!(err.to_string().contains("unknown field"));
}

#[test]
fn rejects_invalid_enum_value() {
    let raw = r#"
[apps]
editor = "emacs"
"#;
    let err = UserManifest::parse_str(raw, Path::new("envium.toml")).unwrap_err();
    assert!(err.to_string().contains("unknown variant"));
}

#[test]
fn rejects_path_traversal_and_invalid_mode_and_windows_root() {
    let traversal = r#"
[[files]]
src = "../secret"
target = "debian"
dest = "~/.secret"
"#;
    assert!(UserManifest::parse_str(traversal, Path::new("envium.toml")).is_err());

    let bad_mode = r#"
[[files]]
src = "debian/home/.local/bin/tool"
target = "debian"
dest = "~/.local/bin/tool"
mode = "999"
"#;
    assert!(UserManifest::parse_str(bad_mode, Path::new("envium.toml")).is_err());

    let win_root = r#"
[[files]]
src = "windows/home/.wslconfig"
target = "windows"
dest = "~/.wslconfig"
owner = "root"
"#;
    assert!(UserManifest::parse_str(win_root, Path::new("envium.toml")).is_err());
}

#[test]
fn rejects_duplicate_explicit_src() {
    let dup = r#"
[[files]]
src = "debian/home/.bashrc"
target = "debian"
dest = "~/.bashrc"

[[files]]
src = "debian/home/.bashrc"
target = "debian"
dest = "~/.bashrc.alt"
"#;
    assert!(UserManifest::parse_str(dup, Path::new("envium.toml")).is_err());
}

#[test]
fn validates_sync_dirs_schema() {
    let unpaired = r#"
[[sync_dirs]]
src = "custom/dir"
target = "debian"
"#;
    assert!(UserManifest::parse_str(unpaired, Path::new("envium.toml")).is_err());

    let win_root = r#"
[[sync_dirs]]
src = "windows/appdata/Zed/themes"
owner = "root"
"#;
    assert!(UserManifest::parse_str(win_root, Path::new("envium.toml")).is_err());

    let dup_sync = r#"
[[sync_dirs]]
src = "debian/home/.gemini/config/plugins/env-core"

[[sync_dirs]]
src = "debian/home/.gemini/config/plugins/env-core/"
"#;
    assert!(UserManifest::parse_str(dup_sync, Path::new("envium.toml")).is_err());
}
