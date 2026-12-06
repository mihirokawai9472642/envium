use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path as StdPath};

use serde::{Deserialize, Serialize};

use crate::error::{EnviumError, Result};

/// Strictly typed schema for `user.envium`'s `envium.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserManifest {
    #[serde(default)]
    pub apps: AppsConfig,
    #[serde(default)]
    pub packages: PackagesConfig,
    #[serde(default)]
    pub files: Vec<ExplicitFileMapping>,
    #[serde(default)]
    pub sync_dirs: Vec<SyncDirSpec>,
    #[serde(default)]
    pub hooks: Vec<HookSpec>,
}

/// Personal application slots selected by strict enums.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppsConfig {
    #[serde(default)]
    pub password_manager: PasswordManager,
    #[serde(default)]
    pub editor: Editor,
    #[serde(default)]
    pub browser: Browser,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PasswordManager {
    #[serde(rename = "1password")]
    OnePassword,
    Bitwarden,
    Keeper,
    #[default]
    None,
}

impl PasswordManager {
    pub fn winget_spec(self) -> Option<(&'static str, bool)> {
        match self {
            Self::OnePassword => Some(("AgileBits.1Password", true)),
            Self::Bitwarden => Some(("Bitwarden.Bitwarden", true)),
            Self::Keeper => Some(("KeeperSecurity.KeeperDesktop", true)),
            Self::None => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Editor {
    Zed,
    Vscode,
    Neovim,
    #[default]
    None,
}

impl Editor {
    pub fn winget_spec(self) -> Option<(&'static str, bool)> {
        match self {
            Self::Zed => Some(("ZedIndustries.Zed", true)),
            Self::Vscode => Some(("Microsoft.VisualStudioCode", true)),
            Self::Neovim => Some(("Neovim.Neovim", false)),
            Self::None => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Browser {
    Chrome,
    Firefox,
    Edge,
    Brave,
    #[default]
    None,
}

impl Browser {
    pub fn winget_spec(self) -> Option<(&'static str, bool)> {
        match self {
            Self::Chrome => Some(("Google.Chrome", true)),
            Self::Firefox => Some(("Mozilla.Firefox", true)),
            Self::Edge => Some(("Microsoft.Edge", true)),
            Self::Brave => Some(("Brave.Brave", true)),
            Self::None => None,
        }
    }
}

/// Optional extra packages on top of Envium's built-in baseline and app slots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackagesConfig {
    #[serde(default)]
    pub windows: WindowsPackages,
    #[serde(default)]
    pub debian: DebianPackages,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsPackages {
    #[serde(default)]
    pub extra: Vec<WindowsPackageSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WindowsPackageSpec {
    Id(String),
    Detailed(DetailedWindowsPackage),
}

impl WindowsPackageSpec {
    pub fn id(&self) -> &str {
        match self {
            Self::Id(id) => id,
            Self::Detailed(d) => &d.id,
        }
    }

    pub fn self_updating(&self) -> bool {
        match self {
            Self::Id(_) => false,
            Self::Detailed(d) => d.self_updating,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetailedWindowsPackage {
    pub id: String,
    #[serde(default)]
    pub self_updating: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DebianPackages {
    #[serde(default)]
    pub extrepos: Vec<String>,
    #[serde(default)]
    pub apt: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileTarget {
    Windows,
    Debian,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileOwner {
    #[default]
    User,
    Root,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LineEnding {
    Lf,
    Crlf,
    Raw,
}

/// Explicit file mapping overriding or extending directory conventions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplicitFileMapping {
    pub src: String,
    pub target: FileTarget,
    pub dest: String,
    pub owner: Option<FileOwner>,
    pub mode: Option<String>,
    pub line_ending: Option<LineEnding>,
}

/// Directory whose destination files outside the repository are backed up and pruned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncDirSpec {
    pub src: String,
    pub target: Option<FileTarget>,
    pub dest: Option<String>,
    pub owner: Option<FileOwner>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HookWhen {
    #[default]
    OnChange,
    Always,
}

/// Declarative post-apply sync hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookSpec {
    pub name: String,
    pub target: FileTarget,
    #[serde(default)]
    pub user: FileOwner,
    #[serde(default)]
    pub when: HookWhen,
    #[serde(default)]
    pub watch: Vec<String>,
    pub command: String,
}

impl UserManifest {
    /// Loads and validates `envium.toml`.
    pub fn load(path: &StdPath) -> Result<Self> {
        if !path.exists() {
            return Err(EnviumError::ManifestNotFound(path.to_path_buf()));
        }
        let raw = fs::read_to_string(path)?;
        let manifest: Self = toml::from_str(&raw).map_err(|err| EnviumError::InvalidManifest {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        manifest.validate(path)?;
        Ok(manifest)
    }

    /// Parses and validates a manifest from TOML text (primarily for tests).
    pub fn parse_str(raw: &str, path: &StdPath) -> Result<Self> {
        let manifest: Self = toml::from_str(raw).map_err(|err| EnviumError::InvalidManifest {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        manifest.validate(path)?;
        Ok(manifest)
    }

    /// Performs semantic and safety validation on the parsed manifest.
    pub fn validate(&self, path: &StdPath) -> Result<()> {
        for pkg in &self.packages.windows.extra {
            let id = pkg.id().trim();
            if id.is_empty() || id.chars().any(char::is_whitespace) {
                return Err(EnviumError::InvalidManifest {
                    path: path.to_path_buf(),
                    message: format!("invalid Windows package id `{}`", pkg.id()),
                });
            }
        }

        for name in &self.packages.debian.extrepos {
            if !is_safe_pkg_token(name) {
                return Err(EnviumError::InvalidManifest {
                    path: path.to_path_buf(),
                    message: format!("invalid extrepo name `{name}`"),
                });
            }
        }
        for name in &self.packages.debian.apt {
            if !is_safe_pkg_token(name) {
                return Err(EnviumError::InvalidManifest {
                    path: path.to_path_buf(),
                    message: format!("invalid apt package name `{name}`"),
                });
            }
        }

        let mut seen_srcs = HashSet::new();
        for mapping in &self.files {
            validate_safe_rel_path(&mapping.src)?;
            if !seen_srcs.insert(normalize_slashes(&mapping.src)) {
                return Err(EnviumError::InvalidManifest {
                    path: path.to_path_buf(),
                    message: format!("duplicate [[files]] src `{}`", mapping.src),
                });
            }
            if mapping.dest.trim().is_empty() || contains_parent_dir(&mapping.dest) {
                return Err(EnviumError::UnsafePath(mapping.dest.clone()));
            }
            if mapping.target == FileTarget::Windows && mapping.owner == Some(FileOwner::Root) {
                return Err(EnviumError::InvalidManifest {
                    path: path.to_path_buf(),
                    message: format!(
                        "Windows target `{}` cannot specify owner = \"root\"",
                        mapping.src
                    ),
                });
            }
            if let Some(mode) = &mapping.mode {
                if !is_valid_octal_mode(mode) {
                    return Err(EnviumError::InvalidManifest {
                        path: path.to_path_buf(),
                        message: format!("invalid POSIX mode `{mode}` for `{}`", mapping.src),
                    });
                }
            }
        }

        let mut seen_sync_dirs = HashSet::new();
        for dir in &self.sync_dirs {
            let trimmed_src = normalize_slashes(dir.src.trim())
                .trim_end_matches('/')
                .to_string();
            validate_safe_rel_path(&trimmed_src)?;
            if !seen_sync_dirs.insert(trimmed_src.clone()) {
                return Err(EnviumError::InvalidManifest {
                    path: path.to_path_buf(),
                    message: format!("duplicate [[sync_dirs]] src `{}`", dir.src),
                });
            }
            if dir.target.is_some() != dir.dest.is_some() {
                return Err(EnviumError::InvalidManifest {
                    path: path.to_path_buf(),
                    message: format!(
                        "[[sync_dirs]] `{}` must specify both `target` and `dest`, or neither",
                        dir.src
                    ),
                });
            }
            if let Some(dest) = &dir.dest {
                if dest.trim().is_empty() || contains_parent_dir(dest) {
                    return Err(EnviumError::UnsafePath(dest.clone()));
                }
            }
            let inferred_windows = dir.target == Some(FileTarget::Windows)
                || (dir.target.is_none() && trimmed_src.starts_with("windows/"));
            if inferred_windows && dir.owner == Some(FileOwner::Root) {
                return Err(EnviumError::InvalidManifest {
                    path: path.to_path_buf(),
                    message: format!(
                        "Windows [[sync_dirs]] `{}` cannot specify owner = \"root\"",
                        dir.src
                    ),
                });
            }
        }

        for hook in &self.hooks {
            if hook.name.trim().is_empty() {
                return Err(EnviumError::InvalidManifest {
                    path: path.to_path_buf(),
                    message: "hook name must not be empty".to_string(),
                });
            }
            if hook.command.trim().is_empty() {
                return Err(EnviumError::InvalidManifest {
                    path: path.to_path_buf(),
                    message: format!("hook `{}` command must not be empty", hook.name),
                });
            }
            if hook.target == FileTarget::Windows && hook.user == FileOwner::Root {
                return Err(EnviumError::InvalidManifest {
                    path: path.to_path_buf(),
                    message: format!("Windows hook `{}` cannot use user = \"root\"", hook.name),
                });
            }
            for watch_path in &hook.watch {
                validate_safe_rel_path(watch_path)?;
            }
        }

        Ok(())
    }
}

pub fn normalize_slashes(raw: &str) -> String {
    raw.replace('\\', "/")
}

pub fn contains_parent_dir(raw: &str) -> bool {
    let normalized = normalize_slashes(raw);
    StdPath::new(&normalized)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
}

pub fn validate_safe_rel_path(raw: &str) -> Result<()> {
    let normalized = normalize_slashes(raw);
    if normalized.trim().is_empty()
        || normalized.starts_with('/')
        || normalized.contains('\0')
        || normalized.as_bytes().get(1) == Some(&b':')
        || contains_parent_dir(&normalized)
    {
        return Err(EnviumError::UnsafePath(raw.to_string()));
    }
    Ok(())
}

fn is_valid_octal_mode(mode: &str) -> bool {
    (3..=4).contains(&mode.len()) && mode.chars().all(|c| ('0'..='7').contains(&c))
}

fn is_safe_pkg_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | ':'))
}
