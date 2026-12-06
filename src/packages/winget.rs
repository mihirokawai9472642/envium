use crate::error::Result;
use crate::packages::ManagedWindowsPackage;
use crate::runner::{CommandRunner, CommandSpec};

pub const WINGET_EXE: &str = "winget.exe";
const WINGET_NO_APPLICATIONS_FOUND: i32 = -1_978_335_212; // 0x8A150014
const WINGET_UPDATE_NOT_APPLICABLE: i32 = -1_978_335_189; // 0x8A15002B

#[derive(Debug, Clone, Default, PartialEq, Eq)]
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
    Ok(output.success()
        && output
            .stdout_str()
            .lines()
            .any(|line| line_contains_exact_id(line, id)))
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
    let stdout = output.stdout_str();
    Ok(stdout.lines().any(|line| {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let Some(pos) = tokens.iter().position(|tok| tok.eq_ignore_ascii_case(id)) else {
            return false;
        };
        let trailing = &tokens[pos + 1..];
        trailing.len() >= 2
            && trailing
                .iter()
                .any(|tok| tok.chars().next().is_some_and(|c| c.is_ascii_digit()))
    }))
}

fn line_contains_exact_id(line: &str, id: &str) -> bool {
    line.split_whitespace()
        .any(|tok| tok.eq_ignore_ascii_case(id))
}

/// Installs missing explicit packages and upgrades non-self-updating packages.
///
/// Never runs `winget upgrade --all`.
pub fn sync(
    runner: &dyn CommandRunner,
    packages: &[ManagedWindowsPackage],
    check_only: bool,
) -> Result<WingetSyncReport> {
    let mut report = WingetSyncReport::default();

    for pkg in packages {
        if !is_installed(runner, &pkg.id)? {
            if check_only {
                report.pending_install.push(pkg.id.clone());
            } else {
                let output = runner.run(&CommandSpec::new(WINGET_EXE).args([
                    "install",
                    "--id",
                    &pkg.id,
                    "--exact",
                    "--accept-source-agreements",
                    "--accept-package-agreements",
                    "--disable-interactivity",
                ]))?;
                output.ensure_success("winget.exe install")?;
                report.installed.push(pkg.id.clone());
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
