use std::path::Path;
use std::process::ExitCode;

use serde::Serialize;

use crate::cli::ApplyArgs;
use crate::commands::resolve_git_program;
use crate::config::MachineConfig;
use crate::error::{EnviumError, Result};
use crate::files::{self, ApplyFilesReport, FileChangeAction};
use crate::hooks::{self, HooksReport};
use crate::manifest::UserManifest;
use crate::paths::{EnviumPaths, WindowsDirs};
use crate::runner::{CommandRunner, CommandSpec};
use crate::ui::Ui;
use crate::wsl::WslClient;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApplyReport {
    pub repo_pulled: bool,
    pub files: ApplyFilesReport,
    pub hooks: HooksReport,
}

/// Runs `envium apply` from CLI and returns exit code (2 when `--exit-code` sees changes).
pub fn run(
    args: &ApplyArgs,
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    runner: &dyn CommandRunner,
    ui: &Ui,
) -> Result<ExitCode> {
    let report = run_with_preapplied_ui(args, paths, win_dirs, runner, None, ui)?;
    if ui.json {
        let out = serde_json::to_string_pretty(&report)
            .map_err(|err| EnviumError::Platform(format!("JSON serialization failed: {err}")))?;
        println!("{out}");
    } else {
        print_report(args.check, args.stat, &report, false, ui);
    }

    let has_changes = report.repo_pulled
        || !report.files.created.is_empty()
        || !report.files.updated.is_empty()
        || !report.files.deleted.is_empty()
        || !report.hooks.planned.is_empty()
        || !report.hooks.executed.is_empty();
    if args.exit_code && has_changes {
        Ok(ExitCode::from(2))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

/// Executes file-only deployment and sync hooks against injectable paths and runner.
pub fn run_with<R: CommandRunner + ?Sized>(
    args: &ApplyArgs,
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    runner: &R,
) -> Result<ApplyReport> {
    run_with_preapplied(args, paths, win_dirs, runner, None)
}

pub(crate) fn run_with_preapplied<R: CommandRunner + ?Sized>(
    args: &ApplyArgs,
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    runner: &R,
    preapplied: Option<ApplyFilesReport>,
) -> Result<ApplyReport> {
    let ui = Ui::plain();
    run_with_preapplied_ui(args, paths, win_dirs, runner, preapplied, &ui)
}

pub(crate) fn run_with_preapplied_ui<R: CommandRunner + ?Sized>(
    args: &ApplyArgs,
    paths: &EnviumPaths,
    win_dirs: &WindowsDirs,
    runner: &R,
    preapplied: Option<ApplyFilesReport>,
    ui: &Ui,
) -> Result<ApplyReport> {
    if args.pull && args.check {
        return Err(EnviumError::Platform(
            "--pull cannot be combined with --check".to_string(),
        ));
    }

    let config = MachineConfig::load(&paths.config_path)?;
    let repo_pulled = if args.pull {
        let step = ui.start_step("Pulling ~/.envium/repo (--ff-only)");
        pull_repo(&runner, &paths.repo_dir)?;
        step.finish_ok();
        true
    } else {
        false
    };
    let manifest = UserManifest::load(&paths.manifest_path())?;
    let entries = files::resolve_entries(&paths.repo_dir, &manifest, win_dirs, &config.wsl_user)?;
    let sync_dirs =
        files::resolve_sync_dirs(&paths.repo_dir, &manifest, win_dirs, &config.wsl_user)?;
    let wsl = WslClient::new(&runner, &config.distro);

    let file_step = ui.start_step(if args.check {
        "Checking managed files"
    } else {
        "Syncing managed files"
    });
    let mut files_report = files::apply_files(
        paths,
        &entries,
        &sync_dirs,
        &wsl,
        &config.wsl_user,
        args.check,
    )?;
    file_step.finish_ok();

    if let Some(early) = preapplied {
        merge_preapplied_report(&mut files_report, early);
    }
    let hooks_report = hooks::run_hooks_with_ui(
        &manifest.hooks,
        &files_report.changed_sources,
        &paths.repo_dir,
        &runner,
        &wsl,
        &config.wsl_user,
        args.check,
        ui,
    )?;

    Ok(ApplyReport {
        repo_pulled,
        files: files_report,
        hooks: hooks_report,
    })
}

fn pull_repo(runner: &dyn CommandRunner, repo_dir: &Path) -> Result<()> {
    if !repo_dir.join(".git").exists() {
        return Err(EnviumError::Platform(format!(
            "{} is not a git repository; run `envium init` first",
            repo_dir.display()
        )));
    }
    let git_program = resolve_git_program();
    let dir_str = repo_dir.to_string_lossy().into_owned();
    let status_out = runner.run(&CommandSpec::new(git_program).args([
        "-C",
        &dir_str,
        "status",
        "--porcelain",
    ]))?;
    status_out.ensure_success("git.exe status")?;
    if !status_out.stdout_str().trim().is_empty() {
        return Err(EnviumError::Platform(format!(
            "refusing to pull because {} has uncommitted changes",
            repo_dir.display()
        )));
    }

    let pull_out =
        runner.run(&CommandSpec::new(git_program).args(["-C", &dir_str, "pull", "--ff-only"]))?;
    pull_out.ensure_success("git.exe pull --ff-only")
}

fn merge_preapplied_report(target: &mut ApplyFilesReport, early: ApplyFilesReport) {
    let mut newly_merged = 0usize;
    for diff in early.diffs {
        if target.changed_sources.insert(diff.src_rel.clone()) {
            newly_merged += 1;
            match diff.action {
                FileChangeAction::Create => target.created.push(diff.dest_display.clone()),
                FileChangeAction::Update => target.updated.push(diff.dest_display.clone()),
                FileChangeAction::Delete => target.deleted.push(diff.dest_display.clone()),
            }
            target.diffs.push(diff);
        }
    }
    target.backups.extend(early.backups);
    target.unchanged = target.unchanged.saturating_sub(newly_merged);
}

pub(crate) fn print_report(
    check_only: bool,
    stat_only: bool,
    report: &ApplyReport,
    suppress_wslconfig_note: bool,
    ui: &Ui,
) {
    let prefix = if check_only { "[check] " } else { "" };
    if report.repo_pulled {
        println!("{}", ui.dim("pulled ~/.envium/repo (--ff-only)"));
    }
    for diff in &report.files.diffs {
        match diff.action {
            FileChangeAction::Create => {
                println!(
                    "{prefix}{}: {} -> {}",
                    ui.create_label("create"),
                    diff.src_rel,
                    diff.dest_display
                );
            }
            FileChangeAction::Update => {
                println!(
                    "{prefix}{}: {} -> {}",
                    ui.update_label("update"),
                    diff.src_rel,
                    diff.dest_display
                );
            }
            FileChangeAction::Delete => {
                println!(
                    "{prefix}{}: {}",
                    ui.delete_label("delete"),
                    diff.dest_display
                );
            }
        }
        if check_only && !stat_only && !diff.unified_diff.is_empty() {
            print!("{}", ui.format_diff(&diff.unified_diff));
        }
    }
    if !check_only && !report.files.backups.is_empty() {
        println!(
            "{}",
            ui.dim(&format!(
                "backed up {} overwritten/deleted file(s) under ~/.envium/backups",
                report.files.backups.len()
            ))
        );
    }
    for name in &report.hooks.planned {
        println!("[check] {}: {name}", ui.heading("would run hook"));
    }
    for name in &report.hooks.executed {
        println!("{}: {name}", ui.create_label("ran hook"));
        for (out_name, stdout) in &report.hooks.outputs {
            if out_name == name {
                for line in stdout.lines() {
                    println!("  | {line}");
                }
            }
        }
    }
    println!(
        "{}",
        ui.dim(&format!(
            "{prefix}apply summary: {} created, {} updated, {} deleted, {} unchanged, {} hooks ran",
            report.files.created.len(),
            report.files.updated.len(),
            report.files.deleted.len(),
            report.files.unchanged,
            if check_only {
                report.hooks.planned.len()
            } else {
                report.hooks.executed.len()
            }
        ))
    );
    if !check_only
        && !suppress_wslconfig_note
        && report
            .files
            .changed_sources
            .contains("windows/home/.wslconfig")
    {
        println!(
            "{} windows/home/.wslconfig changed; run `wsl --shutdown` for WSL settings to take effect.",
            ui.warn_tag()
        );
    }
}
