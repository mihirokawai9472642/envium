use std::process::ExitCode;

use clap::{CommandFactory, Parser};

use envium::cli::{Cli, Command};
use envium::commands::{apply, doctor, init, update};
use envium::error::Result;
use envium::paths::EnviumPaths;
use envium::platform::{self, WindowsPlatform};
use envium::runner::SystemCommandRunner;
use envium::self_update::{self, GitHubReleaseFetcher};
use envium::ui::Ui;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let ui = Ui::new(cli.color, cli.verbose, cli.json);
    match run_cli(&cli, &ui) {
        Ok(code) => code,
        Err(err) => {
            ui.print_error(&err);
            ExitCode::FAILURE
        }
    }
}

fn run_cli(cli: &Cli, ui: &Ui) -> Result<ExitCode> {
    if let Command::Completions(args) = &cli.command {
        let mut cmd = Cli::command();
        clap_complete::generate(args.shell, &mut cmd, "envium", &mut std::io::stdout());
        return Ok(ExitCode::SUCCESS);
    }

    let win_platform = platform::default_platform();
    let win_dirs = win_platform.windows_dirs()?;
    let paths = EnviumPaths::from_home(&win_dirs.user_profile);

    self_update::cleanup_old_binary(&paths.old_exe_path);

    let runner = SystemCommandRunner;
    let fetcher = GitHubReleaseFetcher::new();

    match &cli.command {
        Command::Init(args) => init::run(
            args,
            &paths,
            &win_dirs,
            &win_platform,
            &runner,
            &fetcher,
            ui,
        ),
        Command::Apply(args) => apply::run(args, &paths, &win_dirs, &runner, ui),
        Command::Update(args) => update::run(args, &paths, &runner, &fetcher, ui),
        Command::Doctor => doctor::run(&paths, &win_dirs, &win_platform, &runner, ui),
        Command::Completions(_) => unreachable!(),
    }
}
