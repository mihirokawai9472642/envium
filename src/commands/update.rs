use crate::cli::UpdateArgs;
use crate::config::MachineConfig;
use crate::error::Result;
use crate::manifest::UserManifest;
use crate::packages::debian::{self, DebianSyncReport};
use crate::packages::winget::{self, WingetSyncReport};
use crate::packages::PackagePlan;
use crate::paths::EnviumPaths;
use crate::runner::CommandRunner;
use crate::self_update::{self, ReleaseFetcher, SelfUpdateStatus};
use crate::wsl::WslClient;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReport {
    pub self_update: SelfUpdateStatus,
    pub winget: WingetSyncReport,
    pub debian: DebianSyncReport,
}

/// Runs `envium update [--check]` from CLI and prints a concise summary.
pub fn run(
    args: &UpdateArgs,
    paths: &EnviumPaths,
    runner: &dyn CommandRunner,
    fetcher: &dyn ReleaseFetcher,
) -> Result<()> {
    let report = run_with(args, paths, runner, fetcher)?;
    print_report(args.check, &report);
    Ok(())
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
    let config = MachineConfig::load(&paths.config_path)?;
    let manifest = UserManifest::load(&paths.manifest_path())?;
    let plan = PackagePlan::from_manifest(&manifest);

    eprintln!("[1/3] Checking Envium self-update...");
    let self_update =
        self_update::run_self_update(paths, env!("CARGO_PKG_VERSION"), fetcher, args.check)?;

    eprintln!("[2/3] Syncing Windows packages (winget)...");
    let winget_report = winget::sync(&runner, &plan.windows, args.check)?;

    eprintln!("[3/3] Syncing Debian packages (apt + extrepo)...");
    let wsl = WslClient::new(&runner, &config.distro);
    let debian_report = debian::sync(&wsl, &config.wsl_user, &plan, args.check)?;

    Ok(UpdateReport {
        self_update,
        winget: winget_report,
        debian: debian_report,
    })
}

pub(crate) fn print_report(check_only: bool, report: &UpdateReport) {
    let prefix = if check_only { "[check] " } else { "" };
    match &report.self_update {
        SelfUpdateStatus::UpToDate { current } => {
            println!("{prefix}self-update: Envium {current} is up to date");
        }
        SelfUpdateStatus::UpdateAvailable { current, latest } => {
            println!("{prefix}self-update: {current} -> {latest} available");
        }
        SelfUpdateStatus::Updated { from, to } => {
            println!("self-update: upgraded Envium {from} -> {to} (new version takes effect on next invocation)");
        }
        SelfUpdateStatus::NoReleasePublished => {
            println!("{prefix}self-update: no published GitHub release found; continuing");
        }
        SelfUpdateStatus::CheckFailed { reason } => {
            println!("{prefix}self-update: skipped ({reason}); continuing");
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
        println!(
            "{prefix}debian: {} missing packages, {} missing extrepos, {} upgradable packages (based on local apt cache)",
            report.debian.missing_packages.len(),
            report.debian.missing_extrepos.len(),
            report.debian.upgradable_packages.len(),
        );
    } else {
        println!(
            "winget: {} installed, {} upgraded, {} self-updating skipped, {} up to date",
            report.winget.installed.len(),
            report.winget.upgraded.len(),
            report.winget.skipped_self_updating.len(),
            report.winget.up_to_date.len(),
        );
        println!(
            "debian: {} installed, {} extrepos enabled, {} extrepos updated, {} upgraded",
            report.debian.installed_packages.len(),
            report.debian.enabled_extrepos.len(),
            report.debian.updated_extrepos.len(),
            report.debian.upgraded_packages.len(),
        );
        if !report.debian.failed_extrepo_updates.is_empty() {
            eprintln!(
                "Warning: `extrepo update` failed for: {}",
                report.debian.failed_extrepo_updates.join(", ")
            );
        }
    }
}
