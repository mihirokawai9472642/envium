pub mod debian;
pub mod winget;

use std::collections::HashSet;

use crate::manifest::UserManifest;

pub const BASE_WINDOWS_PACKAGE_ID: &str = "Git.Git";

pub const BASE_DEBIAN_APT: &[&str] = &["ca-certificates", "curl", "git", "extrepo"];
pub const BASE_DEBIAN_EXTREPOS: &[&str] = &["docker-ce", "github-cli", "mise"];
pub const BASE_DEBIAN_EXTREPO_APT: &[&str] = &[
    "docker-ce",
    "docker-ce-cli",
    "containerd.io",
    "docker-buildx-plugin",
    "docker-compose-plugin",
    "gh",
    "mise",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedWindowsPackage {
    pub id: String,
    pub self_updating: bool,
}

/// Complete, deduplicated three-layer package plan derived from built-in baseline + manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagePlan {
    pub windows: Vec<ManagedWindowsPackage>,
    pub debian_bootstrap_apt: Vec<String>,
    pub debian_extrepos: Vec<String>,
    pub debian_apt: Vec<String>,
}

impl PackagePlan {
    pub fn from_manifest(manifest: &UserManifest) -> Self {
        let mut windows: Vec<ManagedWindowsPackage> = Vec::new();
        let mut push_windows = |id: &str, self_updating: bool| {
            if let Some(existing) = windows.iter_mut().find(|p| p.id.eq_ignore_ascii_case(id)) {
                existing.self_updating |= self_updating;
            } else {
                windows.push(ManagedWindowsPackage {
                    id: id.to_string(),
                    self_updating,
                });
            }
        };

        push_windows(BASE_WINDOWS_PACKAGE_ID, false);
        if let Some((id, self_updating)) = manifest.apps.password_manager.winget_spec() {
            push_windows(id, self_updating);
        }
        if let Some((id, self_updating)) = manifest.apps.editor.winget_spec() {
            push_windows(id, self_updating);
        }
        if let Some((id, self_updating)) = manifest.apps.browser.winget_spec() {
            push_windows(id, self_updating);
        }
        for extra in &manifest.packages.windows.extra {
            push_windows(extra.id().trim(), extra.self_updating());
        }

        let debian_bootstrap_apt: Vec<String> =
            BASE_DEBIAN_APT.iter().map(|s| (*s).to_string()).collect();
        let bootstrap_set: HashSet<&str> = BASE_DEBIAN_APT.iter().copied().collect();

        let mut extrepo_seen = HashSet::new();
        let mut debian_extrepos = Vec::new();
        for name in BASE_DEBIAN_EXTREPOS
            .iter()
            .copied()
            .chain(manifest.packages.debian.extrepos.iter().map(String::as_str))
        {
            if extrepo_seen.insert(name.to_string()) {
                debian_extrepos.push(name.to_string());
            }
        }

        let mut apt_seen = HashSet::new();
        let mut debian_apt = Vec::new();
        for pkg in BASE_DEBIAN_EXTREPO_APT
            .iter()
            .copied()
            .chain(manifest.packages.debian.apt.iter().map(String::as_str))
        {
            if !bootstrap_set.contains(pkg) && apt_seen.insert(pkg.to_string()) {
                debian_apt.push(pkg.to_string());
            }
        }

        Self {
            windows,
            debian_bootstrap_apt,
            debian_extrepos,
            debian_apt,
        }
    }
}
