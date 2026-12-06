use clap::{Args, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;

use crate::ssh_agent::SshAgentProvider;

/// When to emit ANSI colors on stdout/stderr.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ColorChoice {
    #[default]
    Auto,
    Always,
    Never,
}

/// Opinionated Windows + WSL (Debian) development environment manager.
#[derive(Debug, Parser)]
#[command(name = "envium", version, about)]
pub struct Cli {
    /// Control colored terminal output (respects NO_COLOR in `auto` mode).
    #[arg(long, global = true, value_enum, default_value_t = ColorChoice::Auto)]
    pub color: ColorChoice,

    /// Show detailed step progress and full package lists.
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Emit machine-readable JSON output for supported commands (`apply`, `update`, `doctor`).
    #[arg(long, global = true)]
    pub json: bool,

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
    /// Run read-only diagnostics on Envium, SSH agent, repo, and WSL Debian.
    Doctor,
    /// Generate shell completion scripts for PowerShell, bash, zsh, etc.
    Completions(CompletionsArgs),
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
    #[arg(long, conflicts_with = "pull")]
    pub check: bool,

    /// Pull the latest clean fast-forward changes from origin in ~/.envium/repo before applying.
    #[arg(long, conflicts_with = "check")]
    pub pull: bool,

    /// Show changed file paths and summary without printing full unified diffs.
    #[arg(long)]
    pub stat: bool,

    /// Return exit code 2 when changes or hooks are applied or planned (useful in scripts).
    #[arg(long)]
    pub exit_code: bool,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Show available self-update and package updates without installing or upgrading anything.
    #[arg(long)]
    pub check: bool,

    /// Return exit code 2 when updates are available or performed (useful in scripts).
    #[arg(long)]
    pub exit_code: bool,
}

#[derive(Debug, Args)]
pub struct CompletionsArgs {
    /// Target shell for generated completions.
    #[arg(value_enum)]
    pub shell: Shell,
}
