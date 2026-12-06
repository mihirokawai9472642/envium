use crate::error::{EnviumError, Result};
use crate::manifest::FileOwner;
use crate::runner::CommandRunner;
use crate::wsl::WslClient;

pub const WINDOWS_SSH_EXE_IN_WSL: &str = "/mnt/c/Windows/System32/OpenSSH/ssh.exe";

/// Abstraction for how WSL connects to the Windows SSH agent.
///
/// Kept isolated so MVP `ssh.exe` delegation can be replaced later with Unix socket
/// forwarding (e.g. `npiperelay` + `socat`) without changing callers.
pub trait WslSshBridge {
    fn name(&self) -> &'static str;
    fn git_ssh_command(&self) -> &'static str;
    fn verify<R: CommandRunner>(&self, wsl: &WslClient<'_, R>, wsl_user: &str) -> Result<()>;
}

/// MVP bridge that delegates WSL SSH operations to Windows `ssh.exe`.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsSshExeBridge;

impl WslSshBridge for WindowsSshExeBridge {
    fn name(&self) -> &'static str {
        "windows-ssh-exe"
    }

    fn git_ssh_command(&self) -> &'static str {
        WINDOWS_SSH_EXE_IN_WSL
    }

    fn verify<R: CommandRunner>(&self, wsl: &WslClient<'_, R>, wsl_user: &str) -> Result<()> {
        let check_cmd = format!("test -x '{WINDOWS_SSH_EXE_IN_WSL}'");
        let output = wsl.run_shell(FileOwner::User, wsl_user, &check_cmd)?;
        if output.success() {
            return Ok(());
        }
        Err(EnviumError::SshAgentVerification {
            provider: self.name().to_string(),
            reason: format!(
                "{WINDOWS_SSH_EXE_IN_WSL} is not executable from WSL Debian (exit {})",
                output.status_code
            ),
        })
    }
}
