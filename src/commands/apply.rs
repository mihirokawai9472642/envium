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
    print_report(args.check, &report, false);
    Ok(())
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
    let config = MachineConfig::load(&paths.config_path)?;
    let manifest = UserManifest::load(&paths.manifest_path())?;
    let entries = files::resolve_entries(&paths.repo_dir, &manifest, win_dirs, &config.wsl_user)?;
    let sync_dirs =
        files::resolve_sync_dirs(&paths.repo_dir, &manifest, win_dirs, &config.wsl_user)?;
    let wsl = WslClient::new(&runner, &config.distro);

    let mut files_report = files::apply_files(
        paths,
        &entries,
        &sync_dirs,
        &wsl,
        &config.wsl_user,
        args.check,
    )?;
    if let Some(early) = preapplied {
        merge_preapplied_report(&mut files_report, early);
    }
    let hooks_report = hooks::run_hooks(
        &manifest.hooks,
        &files_report.changed_sources,
        &paths.repo_dir,
        &runner,
        &wsl,
        &config.wsl_user,
        args.check,
    )?;

    Ok(ApplyReport {
        files: files_report,
        hooks: hooks_report,
    })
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

pub(crate) fn print_report(check_only: bool, report: &ApplyReport, suppress_wslconfig_note: bool) {
    let prefix = if check_only { "[check] " } else { "" };
    for diff in &report.files.diffs {
        match diff.action {
            FileChangeAction::Create => {
                println!("{prefix}create: {} -> {}", diff.src_rel, diff.dest_display);
            }
            FileChangeAction::Update => {
                println!("{prefix}update: {} -> {}", diff.src_rel, diff.dest_display);
            }
            FileChangeAction::Delete => {
                println!("{prefix}delete: {}", diff.dest_display);
            }
        }
        if check_only && !diff.unified_diff.is_empty() {
            print!("{}", diff.unified_diff);
        }
    }
    if !check_only && !report.files.backups.is_empty() {
        println!(
            "backed up {} overwritten/deleted file(s) under ~/.envium/backups",
            report.files.backups.len()
        );
    }
    for name in &report.hooks.planned {
        println!("[check] would run hook: {name}");
    }
    for name in &report.hooks.executed {
        println!("ran hook: {name}");
        for (out_name, stdout) in &report.hooks.outputs {
            if out_name == name {
                for line in stdout.lines() {
                    println!("  | {line}");
                }
            }
        }
    }
    println!(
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
    );
    if !check_only
        && !suppress_wslconfig_note
        && report
            .files
            .changed_sources
            .contains("windows/home/.wslconfig")
    {
        println!(
            "Note: windows/home/.wslconfig changed; run `wsl --shutdown` for WSL settings to take effect."
        );
    }
}
