use std::fmt;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::error::{EnviumError, Result};
use crate::packages::winget;
use crate::platform::WindowsPlatform;
use crate::runner::{CommandRunner, CommandSpec};

pub const WINDOWS_SSH_ADD_EXE: &str = r"C:\Windows\System32\OpenSSH\ssh-add.exe";

/// Supported Windows SSH agent providers backing `\\.\pipe\openssh-ssh-agent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SshAgentProvider {
    #[value(name = "openssh")]
    Openssh,
    #[serde(rename = "1password")]
    #[value(name = "1password")]
    OnePassword,
    #[value(name = "bitwarden")]
    Bitwarden,
    #[value(name = "keeper")]
    Keeper,
}

impl SshAgentProvider {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Openssh => "Windows OpenSSH Agent",
            Self::OnePassword => "1Password SSH Agent",
            Self::Bitwarden => "Bitwarden SSH Agent",
            Self::Keeper => "Keeper SSH Agent",
        }
    }

    pub fn winget_id(self) -> Option<&'static str> {
        match self {
            Self::Openssh => None,
            Self::OnePassword => Some("AgileBits.1Password"),
            Self::Bitwarden => Some("Bitwarden.Bitwarden"),
            Self::Keeper => Some("KeeperSecurity.KeeperDesktop"),
        }
    }

    pub fn uses_os_agent_service(self) -> bool {
        matches!(self, Self::Openssh)
    }
}

impl fmt::Display for SshAgentProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Openssh => "openssh",
            Self::OnePassword => "1password",
            Self::Bitwarden => "bitwarden",
            Self::Keeper => "keeper",
        };
        f.write_str(s)
    }
}

/// Result of verifying the Windows SSH agent Named Pipe and loaded identities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SshAgentStatus {
    Ready { key_count: usize },
    NoKeysLoaded,
}

/// Configures the selected SSH agent provider (preventing Named Pipe conflicts)
/// and verifies connectivity via `\\.\pipe\openssh-ssh-agent` and `ssh-add.exe -l`.
pub fn configure_and_verify(
    provider: SshAgentProvider,
    runner: &dyn CommandRunner,
    platform: &dyn WindowsPlatform,
) -> Result<SshAgentStatus> {
    if let Some(id) = provider.winget_id() {
        winget::ensure_installed(runner, id)?;
    }

    // Only OpenSSH uses the OS `ssh-agent` service; third-party agents own the same Named Pipe.
    platform.configure_openssh_agent_service(provider.uses_os_agent_service())?;

    if !platform.ssh_agent_pipe_exists() {
        let hint = match provider {
            SshAgentProvider::Openssh => "Ensure the Windows `ssh-agent` service is running.",
            SshAgentProvider::OnePassword => {
                "Open 1Password and enable Settings -> Developer -> Use the SSH agent."
            }
            SshAgentProvider::Bitwarden => {
                "Open Bitwarden Desktop and enable the SSH agent in Settings."
            }
            SshAgentProvider::Keeper => "Open Keeper Desktop and enable the SSH Agent integration.",
        };
        return Err(EnviumError::SshAgentVerification {
            provider: provider.to_string(),
            reason: format!(r"Named Pipe \\.\pipe\openssh-ssh-agent is not available. {hint}"),
        });
    }

    let output = runner.run(&CommandSpec::new(WINDOWS_SSH_ADD_EXE).arg("-l"))?;
    match output.status_code {
        0 => {
            let key_count = output
                .stdout_str()
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            Ok(SshAgentStatus::Ready { key_count })
        }
        1 => Ok(SshAgentStatus::NoKeysLoaded),
        code => Err(EnviumError::SshAgentVerification {
            provider: provider.to_string(),
            reason: format!(
                "ssh-add.exe -l exited with {code}: {}",
                output.stderr_str().trim()
            ),
        }),
    }
}
