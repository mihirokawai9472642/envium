use std::process::ExitCode;

use serde::Serialize;

use crate::cli::UpdateArgs;
use crate::config::MachineConfig;
use crate::error::{EnviumError, Result};
use crate::manifest::UserManifest;
use crate::packages::debian::{self, DebianSyncReport};
use crate::packages::winget::{self, WingetSyncReport};
use crate::packages::PackagePlan;
use crate::paths::EnviumPaths;
use crate::runner::CommandRunner;
use crate::self_update::{self, ReleaseFetcher, SelfUpdateStatus};
use crate::ui::Ui;
use crate::wsl::WslClient;

const MAX_LISTED_PACKAGES: usize = 15;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateReport {
    pub self_update: SelfUpdateStatus,
    pub winget: WingetSyncReport,
    pub debian: DebianSyncReport,
}

/// Runs `envium update` from CLI and returns exit code (2 when `--exit-code` sees updates).
pub fn run(
    args: &UpdateArgs,
    paths: &EnviumPaths,
    runner: &dyn CommandRunner,
    fetcher: &dyn ReleaseFetcher,
    ui: &Ui,
) -> Result<ExitCode> {
    let report = run_with_ui(args, paths, runner, fetcher, ui)?;
    if ui.json {
        let out = serde_json::to_string_pretty(&report)
            .map_err(|err| EnviumError::Platform(format!("JSON serialization failed: {err}")))?;
        println!("{out}");
    } else {
        print_report(args.check, &report, ui);
    }

    let has_updates = matches!(
        report.self_update,
        SelfUpdateStatus::UpdateAvailable { .. } | SelfUpdateStatus::Updated { .. }
    ) || !report.winget.pending_install.is_empty()
        || !report.winget.pending_upgrade.is_empty()
        || !report.winget.installed.is_empty()
        || !report.winget.upgraded.is_empty()
        || !report.debian.missing_packages.is_empty()
        || !report.debian.missing_extrepos.is_empty()
        || !report.debian.upgradable_packages.is_empty()
        || !report.debian.installed_packages.is_empty()
        || !report.debian.enabled_extrepos.is_empty()
        || !report.debian.upgraded_packages.is_empty();

    if args.exit_code && has_updates {
        Ok(ExitCode::from(2))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

/// Executes package-only updates (`envium.exe` + `winget` + Debian `apt`/`extrepo`).
///
/// Never runs `git pull` on `~/.envium/repo`.
pub fn run_with<R: CommandRunner + ?Sized>(
    args: &UpdateArgs,
    paths: &EnviumPaths,
    runner: &R,
    fetcher: &dyn ReleaseFetcher,
) -> Result<UpdateReport> {
    let ui = Ui::plain();
    run_with_ui(args, paths, runner, fetcher, &ui)
}

pub(crate) fn run_with_ui<R: CommandRunner + ?Sized>(
    args: &UpdateArgs,
    paths: &EnviumPaths,
    runner: &R,
    fetcher: &dyn ReleaseFetcher,
    ui: &Ui,
) -> Result<UpdateReport> {
    let config = MachineConfig::load(&paths.config_path)?;
    let manifest = UserManifest::load(&paths.manifest_path())?;
    let plan = PackagePlan::from_manifest(&manifest);

    let step1 = ui.start_step("[1/3] Checking Envium self-update");
    let self_update =
        self_update::run_self_update(paths, env!("CARGO_PKG_VERSION"), fetcher, args.check)?;
    step1.finish_ok();

    let step2 = ui.start_step("[2/3] Syncing Windows packages (winget)");
    let winget_report = winget::sync_with_progress(&runner, &plan.windows, args.check, &mut |m| {
        step2.set_message(m);
    })?;
    step2.finish_ok();

    let step3 = ui.start_step("[3/3] Syncing Debian packages (apt + extrepo)");
    let wsl = WslClient::new(&runner, &config.distro);
    let debian_report =
        debian::sync_with_progress(&wsl, &config.wsl_user, &plan, args.check, &mut |m| {
            step3.set_message(m);
        })?;
    step3.finish_ok();

    Ok(UpdateReport {
        self_update,
        winget: winget_report,
        debian: debian_report,
    })
}

pub(crate) fn print_report(check_only: bool, report: &UpdateReport, ui: &Ui) {
    let prefix = if check_only { "[check] " } else { "" };
    match &report.self_update {
        SelfUpdateStatus::UpToDate { current } => {
            println!("{prefix}self-update: Envium {current} is up to date");
        }
        SelfUpdateStatus::UpdateAvailable { current, latest } => {
            println!(
                "{prefix}{}: {current} -> {latest} available",
                ui.update_label("self-update")
            );
        }
        SelfUpdateStatus::Updated { from, to } => {
            println!(
                "{}: upgraded Envium {from} -> {to} (new version takes effect on next invocation)",
                ui.create_label("self-update")
            );
        }
        SelfUpdateStatus::NoReleasePublished => {
            println!("{prefix}self-update: no published GitHub release found; continuing");
        }
        SelfUpdateStatus::CheckFailed { reason } => {
            println!("{prefix}{}: skipped ({reason}); continuing", ui.warn_tag());
        }
    }

    if check_only {
        println!(
            "{prefix}winget: {} pending install, {} pending upgrade, {} self-updating skipped, {} up to date",
            report.winget.pending_install.len(),
            report.winget.pending_upgrade.len(),
            report.winget.skipped_self_updating.len(),
            report.winget.up_to_date.len(),
        );
        print_pkg_list("  pending install", &report.winget.pending_install, ui);
        print_pkg_list("  pending upgrade", &report.winget.pending_upgrade, ui);

        println!(
            "{prefix}debian: {} missing packages, {} missing extrepos, {} upgradable packages (based on local apt cache)",
            report.debian.missing_packages.len(),
            report.debian.missing_extrepos.len(),
            report.debian.upgradable_packages.len(),
        );
        print_pkg_list("  missing packages", &report.debian.missing_packages, ui);
        print_pkg_list("  missing extrepos", &report.debian.missing_extrepos, ui);
        print_pkg_list(
            "  upgradable packages",
            &report.debian.upgradable_packages,
            ui,
        );
    } else {
        println!(
            "winget: {} installed, {} upgraded, {} self-updating skipped, {} up to date",
            report.winget.installed.len(),
            report.winget.upgraded.len(),
            report.winget.skipped_self_updating.len(),
            report.winget.up_to_date.len(),
        );
        print_pkg_list("  installed", &report.winget.installed, ui);
        print_pkg_list("  upgraded", &report.winget.upgraded, ui);

        println!(
            "debian: {} installed, {} extrepos enabled, {} extrepos updated, {} upgraded",
            report.debian.installed_packages.len(),
            report.debian.enabled_extrepos.len(),
            report.debian.updated_extrepos.len(),
            report.debian.upgraded_packages.len(),
        );
        print_pkg_list("  installed", &report.debian.installed_packages, ui);
        print_pkg_list("  enabled extrepos", &report.debian.enabled_extrepos, ui);
        print_pkg_list("  upgraded", &report.debian.upgraded_packages, ui);

        if !report.debian.failed_extrepo_updates.is_empty() {
            eprintln!(
                "{} `extrepo update` failed for: {}",
                ui.warn_tag(),
                report.debian.failed_extrepo_updates.join(", ")
            );
        }
    }
}

/// Formats a package list concisely, truncating past 15 entries unless `verbose` is enabled.
pub fn format_package_list(items: &[String], verbose: bool) -> String {
    if verbose || items.len() <= MAX_LISTED_PACKAGES {
        items.join(", ")
    } else {
        let head = items[..MAX_LISTED_PACKAGES].join(", ");
        let remaining = items.len() - MAX_LISTED_PACKAGES;
        format!("{head}, ... and {remaining} more (use -v for full list)")
    }
}

fn print_pkg_list(label: &str, items: &[String], ui: &Ui) {
    if items.is_empty() {
        return;
    }
    println!("{label}: {}", format_package_list(items, ui.verbose));
}
