use serde::Serialize;

use crate::error::Result;
use crate::packages::ManagedWindowsPackage;
use crate::runner::{CommandRunner, CommandSpec};

pub const WINGET_EXE: &str = "winget.exe";
const WINGET_NO_APPLICATIONS_FOUND: i32 = -1_978_335_212; // 0x8A150014
const WINGET_UPDATE_NOT_APPLICABLE: i32 = -1_978_335_189; // 0x8A15002B
const WINGET_PACKAGE_ALREADY_INSTALLED: i32 = -1_978_335_135; // 0x8A150061

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WingetSyncReport {
    pub installed: Vec<String>,
    pub upgraded: Vec<String>,
    pub skipped_self_updating: Vec<String>,
    pub up_to_date: Vec<String>,
    pub pending_install: Vec<String>,
    pub pending_upgrade: Vec<String>,
}

/// Checks whether a specific exact winget package ID is installed.
pub fn is_installed(runner: &dyn CommandRunner, id: &str) -> Result<bool> {
    let output = runner.run(&CommandSpec::new(WINGET_EXE).args([
        "list",
        "--id",
        id,
        "--exact",
        "--accept-source-agreements",
        "--disable-interactivity",
    ]))?;
    let stdout = output.stdout_str().replace('\r', "\n");
    Ok(output.success()
        && stdout
            .lines()
            .any(|line| line_contains_package_id(line, id)))
}

/// Installs a single exact winget package ID if missing. Returns true if installed now.
pub fn ensure_installed(runner: &dyn CommandRunner, id: &str) -> Result<bool> {
    if is_installed(runner, id)? {
        return Ok(false);
    }
    let output = runner.run(&CommandSpec::new(WINGET_EXE).args([
        "install",
        "--id",
        id,
        "--exact",
        "--accept-source-agreements",
        "--accept-package-agreements",
        "--disable-interactivity",
    ]))?;
    if matches!(
        output.status_code,
        WINGET_UPDATE_NOT_APPLICABLE | WINGET_PACKAGE_ALREADY_INSTALLED
    ) {
        return Ok(false);
    }
    output.ensure_success("winget.exe install")?;
    Ok(true)
}

/// Checks whether an installed package has an upgrade available in winget
/// using locale-independent column token matching.
pub fn has_available_upgrade(runner: &dyn CommandRunner, id: &str) -> Result<bool> {
    let output = runner.run(&CommandSpec::new(WINGET_EXE).args([
        "list",
        "--id",
        id,
        "--exact",
        "--upgrade-available",
        "--accept-source-agreements",
        "--disable-interactivity",
    ]))?;
    if !output.success() {
        return Ok(false);
    }
    let stdout = output.stdout_str().replace('\r', "\n");
    Ok(stdout.lines().any(|line| {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let Some(pos) = tokens
            .iter()
            .position(|tok| token_matches_package_id(tok, id))
        else {
            return false;
        };
        let trailing = &tokens[pos + 1..];
        trailing.len() >= 2
            && trailing
                .iter()
                .any(|tok| tok.chars().next().is_some_and(|c| c.is_ascii_digit()))
    }))
}

fn line_contains_package_id(line: &str, id: &str) -> bool {
    line.split_whitespace()
        .any(|tok| token_matches_package_id(tok, id))
}

fn token_matches_package_id(tok: &str, id: &str) -> bool {
    if tok.eq_ignore_ascii_case(id) {
        return true;
    }
    if let Some(prefix) = tok.strip_suffix('…').or_else(|| tok.strip_suffix("...")) {
        return prefix.len() >= 8
            && prefix.len() < id.len()
            && id
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix));
    }
    false
}

/// Installs missing explicit packages and upgrades non-self-updating packages.
///
/// Never runs `winget upgrade --all`.
pub fn sync(
    runner: &dyn CommandRunner,
    packages: &[ManagedWindowsPackage],
    check_only: bool,
) -> Result<WingetSyncReport> {
    sync_with_progress(runner, packages, check_only, &mut |_| {})
}

/// Same as [`sync`], emitting per-package progress descriptions as work runs.
pub fn sync_with_progress(
    runner: &dyn CommandRunner,
    packages: &[ManagedWindowsPackage],
    check_only: bool,
    on_progress: &mut dyn FnMut(&str),
) -> Result<WingetSyncReport> {
    let mut report = WingetSyncReport::default();
    let total = packages.len();

    for (idx, pkg) in packages.iter().enumerate() {
        let step = idx + 1;
        on_progress(&format!("({step}/{total}) checking {}", pkg.id));
        if !is_installed(runner, &pkg.id)? {
            if check_only {
                report.pending_install.push(pkg.id.clone());
            } else {
                on_progress(&format!("({step}/{total}) installing {}", pkg.id));
                let output = runner.run(&CommandSpec::new(WINGET_EXE).args([
                    "install",
                    "--id",
                    &pkg.id,
                    "--exact",
                    "--accept-source-agreements",
                    "--accept-package-agreements",
                    "--disable-interactivity",
                ]))?;
                if matches!(
                    output.status_code,
                    WINGET_UPDATE_NOT_APPLICABLE | WINGET_PACKAGE_ALREADY_INSTALLED
                ) {
                    if pkg.self_updating {
                        report.skipped_self_updating.push(pkg.id.clone());
                    } else {
                        report.up_to_date.push(pkg.id.clone());
                    }
                } else {
                    output.ensure_success("winget.exe install")?;
                    report.installed.push(pkg.id.clone());
                }
            }
            continue;
        }

        if pkg.self_updating {
            report.skipped_self_updating.push(pkg.id.clone());
            continue;
        }

        if check_only {
            if has_available_upgrade(runner, &pkg.id)? {
                report.pending_upgrade.push(pkg.id.clone());
            } else {
                report.up_to_date.push(pkg.id.clone());
            }
        } else if has_available_upgrade(runner, &pkg.id)? {
            on_progress(&format!("({step}/{total}) upgrading {}", pkg.id));
            let output = runner.run(&CommandSpec::new(WINGET_EXE).args([
                "upgrade",
                "--id",
                &pkg.id,
                "--exact",
                "--accept-source-agreements",
                "--accept-package-agreements",
                "--disable-interactivity",
            ]))?;
            if matches!(
                output.status_code,
                WINGET_UPDATE_NOT_APPLICABLE | WINGET_NO_APPLICATIONS_FOUND
            ) {
                report.up_to_date.push(pkg.id.clone());
            } else {
                output.ensure_success("winget.exe upgrade")?;
                report.upgraded.push(pkg.id.clone());
            }
        } else {
            report.up_to_date.push(pkg.id.clone());
        }
    }

    Ok(report)
}
