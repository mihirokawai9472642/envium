use std::process::ExitCode;

use clap::Parser;

use envium::cli::{Cli, Command};
use envium::commands::{apply, init, update};
use envium::error::Result;
use envium::paths::EnviumPaths;
use envium::platform::{self, WindowsPlatform};
use envium::runner::SystemCommandRunner;
use envium::self_update::{self, GitHubReleaseFetcher};

fn main() -> ExitCode {
    match run_cli() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_cli() -> Result<()> {
    let cli = Cli::parse();
    let win_platform = platform::default_platform();
    let win_dirs = win_platform.windows_dirs()?;
    let paths = EnviumPaths::from_home(&win_dirs.user_profile);

    self_update::cleanup_old_binary(&paths.old_exe_path);

    let runner = SystemCommandRunner;
    let fetcher = GitHubReleaseFetcher::new();

    match &cli.command {
        Command::Init(args) => init::run(args, &paths, &win_dirs, &win_platform, &runner, &fetcher),
        Command::Apply(args) => apply::run(args, &paths, &win_dirs, &runner),
        Command::Update(args) => update::run(args, &paths, &runner, &fetcher),
    }
}
