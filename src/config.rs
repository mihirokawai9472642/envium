use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{EnviumError, Result};
use crate::ssh_agent::SshAgentProvider;
use crate::wsl::DEFAULT_DISTRO;

fn default_distro() -> String {
    DEFAULT_DISTRO.to_string()
}

/// Minimal machine-local configuration stored at `~/.envium/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineConfig {
    pub repo_url: String,
    pub wsl_user: String,
    #[serde(default = "default_distro")]
    pub distro: String,
    pub ssh_agent: SshAgentProvider,
}

impl MachineConfig {
    /// Loads and validates `config.toml` from disk.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(EnviumError::ConfigNotFound(path.to_path_buf()));
        }
        let raw = fs::read_to_string(path)?;
        let config: Self = toml::from_str(&raw).map_err(|err| EnviumError::InvalidConfig {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        config.validate(path)?;
        Ok(config)
    }

    /// Validates required fields and safe identifiers.
    pub fn validate(&self, path: &Path) -> Result<()> {
        if self.repo_url.trim().is_empty() {
            return Err(EnviumError::InvalidConfig {
                path: path.to_path_buf(),
                message: "repo_url must not be empty".to_string(),
            });
        }
        if !is_valid_linux_username(&self.wsl_user) {
            return Err(EnviumError::InvalidConfig {
                path: path.to_path_buf(),
                message: format!(
                    "wsl_user `{}` must match ^[a-z_][a-z0-9_-]*$",
                    self.wsl_user
                ),
            });
        }
        if self.distro != DEFAULT_DISTRO {
            return Err(EnviumError::InvalidConfig {
                path: path.to_path_buf(),
                message: format!(
                    "distro `{}` is unsupported; Envium requires `{DEFAULT_DISTRO}`",
                    self.distro
                ),
            });
        }
        Ok(())
    }

    /// Atomically writes `config.toml` via a sibling temporary file.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate(path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let serialized =
            toml::to_string_pretty(self).map_err(|err| EnviumError::InvalidConfig {
                path: path.to_path_buf(),
                message: err.to_string(),
            })?;
        let tmp_path = path.with_extension("toml.tmp");
        fs::write(&tmp_path, serialized)?;
        if path.exists() {
            fs::remove_file(path)?;
        }
        fs::rename(&tmp_path, path)?;
        Ok(())
    }
}

/// Checks whether a Linux username is safe and valid for Debian `useradd`.
pub fn is_valid_linux_username(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        && name.len() <= 32
}
