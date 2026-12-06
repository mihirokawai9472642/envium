use clap::{Args, Parser, Subcommand};

use crate::ssh_agent::SshAgentProvider;

/// Opinionated Windows + WSL (Debian) development environment manager.
#[derive(Debug, Parser)]
#[command(name = "envium", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize ~/.envium, Windows prerequisites, SSH agent, WSL Debian, and apply config.
    Init(InitArgs),
    /// Deploy files from ~/.envium/repo to Windows and WSL and run sync hooks.
    Apply(ApplyArgs),
    /// Update envium.exe and managed packages (winget and Debian apt/extrepo).
    Update(UpdateArgs),
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Skip interactive prompts and require flags or existing config.toml values.
    #[arg(long)]
    pub non_interactive: bool,

    /// Git URL of the user.envium repository to clone into ~/.envium/repo.
    #[arg(long)]
    pub repo_url: Option<String>,

    /// Default Linux username inside the WSL Debian distribution.
    #[arg(long)]
    pub wsl_user: Option<String>,

    /// Windows SSH agent provider used behind \\.\pipe\openssh-ssh-agent.
    #[arg(long, value_enum)]
    pub ssh_agent: Option<SshAgentProvider>,
}

#[derive(Debug, Args)]
pub struct ApplyArgs {
    /// Show pending file diffs and planned hooks without modifying files or running hooks.
    #[arg(long)]
    pub check: bool,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Show available self-update and package updates without installing or upgrading anything.
    #[arg(long)]
    pub check: bool,
}
