use crate::cli::ApplyArgs;
use crate::config::MachineConfig;
use crate::error::Result;
use crate::files::{self, ApplyFilesReport, FileChangeAction};
use crate::hooks::{self, HooksReport};
use crate::manifest::UserManifest;
use crate::paths::{EnviumPaths, WindowsDirs};
use crate::runner::CommandRunner;
use crate::wsl::WslClient;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyReport {
    pub files: ApplyFilesReport,
    pub hooks: HooksReport,
}

/// Runs `envium apply [--check]` from CLI using production defaults.
pub fn run(
    args: &ApplyArgs,
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    runner: &dyn CommandRunner,
) -> Result<()> {
    let report = run_with(args, paths, win_dirs, runner)?;
    print_report(args.check, &report);
    Ok(())
}

/// Executes file-only deployment and sync hooks against injectable paths and runner.
pub fn run_with<R: CommandRunner + ?Sized>(
    args: &ApplyArgs,
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    runner: &R,
) -> Result<ApplyReport> {
    let config = MachineConfig::load(&paths.config_path)?;
    let manifest = UserManifest::load(&paths.manifest_path())?;
    let entries = files::resolve_entries(&paths.repo_dir, &manifest, win_dirs, &config.wsl_user)?;
    let runner_ref = RunnerRef(runner);
    let wsl = WslClient::new(&runner_ref, &config.distro);

    let files_report = files::apply_files(paths, &entries, &wsl, &config.wsl_user, args.check)?;
    let hooks_report = hooks::run_hooks(
        &manifest.hooks,
        &files_report.changed_sources,
        &paths.repo_dir,
        &runner_ref,
        &wsl,
        &config.wsl_user,
        args.check,
    )?;

    Ok(ApplyReport {
        files: files_report,
        hooks: hooks_report,
    })
}

struct RunnerRef<'a, R: ?Sized>(&'a R);

impl<R: CommandRunner + ?Sized> CommandRunner for RunnerRef<'_, R> {
    fn run(&self, spec: &crate::runner::CommandSpec) -> Result<crate::runner::CommandOutput> {
        self.0.run(spec)
    }
}

pub(crate) fn print_report(check_only: bool, report: &ApplyReport) {
    let prefix = if check_only { "[check] " } else { "" };
    for diff in &report.files.diffs {
        let label = match diff.action {
            FileChangeAction::Create => "create",
            FileChangeAction::Update => "update",
        };
        println!("{prefix}{label}: {} -> {}", diff.src_rel, diff.dest_display);
        if check_only && !diff.unified_diff.is_empty() {
            print!("{}", diff.unified_diff);
        }
    }
    if !check_only && !report.files.backups.is_empty() {
        println!(
            "backed up {} overwritten file(s) under ~/.envium/backups",
            report.files.backups.len()
        );
    }
    for name in &report.hooks.planned {
        println!("[check] would run hook: {name}");
    }
    for name in &report.hooks.executed {
        println!("ran hook: {name}");
    }
    println!(
        "{prefix}apply summary: {} created, {} updated, {} unchanged, {} hooks ran",
        report.files.created.len(),
        report.files.updated.len(),
        report.files.unchanged,
        if check_only {
            report.hooks.planned.len()
        } else {
            report.hooks.executed.len()
        }
    );
}
