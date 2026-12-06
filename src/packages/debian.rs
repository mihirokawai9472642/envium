use std::collections::HashSet;

use serde::Serialize;

use crate::error::Result;
use crate::manifest::FileOwner;
use crate::packages::PackagePlan;
use crate::runner::CommandRunner;
use crate::wsl::WslClient;

const DPKG_NONINTERACTIVE_OPTS: &str =
    r#"-o Dpkg::Options::="--force-confdef" -o Dpkg::Options::="--force-confold""#;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DebianSyncReport {
    pub missing_packages: Vec<String>,
    pub missing_extrepos: Vec<String>,
    pub upgradable_packages: Vec<String>,
    pub installed_packages: Vec<String>,
    pub enabled_extrepos: Vec<String>,
    pub updated_extrepos: Vec<String>,
    pub failed_extrepo_updates: Vec<String>,
    pub upgraded_packages: Vec<String>,
}

/// Synchronizes Debian packages via `apt` + `extrepo` using `-u root`.
pub fn sync<R: CommandRunner>(
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
    plan: &PackagePlan,
    check_only: bool,
) -> Result<DebianSyncReport> {
    sync_with_progress(wsl, wsl_user, plan, check_only, &mut |_| {})
}

/// Same as [`sync`], emitting per-phase progress descriptions as work runs.
pub fn sync_with_progress<R: CommandRunner>(
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
    plan: &PackagePlan,
    check_only: bool,
    on_progress: &mut dyn FnMut(&str),
) -> Result<DebianSyncReport> {
    let mut all_desired: Vec<String> = Vec::new();
    for pkg in plan
        .debian_bootstrap_apt
        .iter()
        .chain(plan.debian_apt.iter())
    {
        if !all_desired.contains(pkg) {
            all_desired.push(pkg.clone());
        }
    }

    on_progress("checking installed packages");
    let installed_set = query_installed_packages(wsl, wsl_user, &all_desired)?;
    let missing_bootstrap: Vec<String> = plan
        .debian_bootstrap_apt
        .iter()
        .filter(|p| !installed_set.contains(*p))
        .cloned()
        .collect();
    let missing_all: Vec<String> = all_desired
        .iter()
        .filter(|p| !installed_set.contains(*p))
        .cloned()
        .collect();

    on_progress("checking extrepo sources");
    let missing_extrepos = find_missing_extrepos(wsl, wsl_user, &plan.debian_extrepos)?;

    if check_only {
        on_progress("simulating apt upgrades");
        let upgradable_packages = simulate_apt_upgrades(wsl, wsl_user)?;
        return Ok(DebianSyncReport {
            missing_packages: missing_all,
            missing_extrepos,
            upgradable_packages,
            ..Default::default()
        });
    }

    let mut report = DebianSyncReport::default();

    // 1. Install bootstrap packages (including `extrepo`) first.
    if !missing_bootstrap.is_empty() {
        on_progress(&format!(
            "installing {} bootstrap package(s)",
            missing_bootstrap.len()
        ));
        run_root_shell(
            wsl,
            wsl_user,
            &format!(
                "DEBIAN_FRONTEND=noninteractive apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y {DPKG_NONINTERACTIVE_OPTS} {}",
                missing_bootstrap.join(" ")
            ),
        )?;
        report.installed_packages.extend(missing_bootstrap);
    }

    // 2. Enable any missing extrepo sources (`docker-ce`, `github-cli`, `mise`, ...).
    for repo_name in &missing_extrepos {
        on_progress(&format!("enabling extrepo {repo_name}"));
        run_root_shell(
            wsl,
            wsl_user,
            &format!("DEBIAN_FRONTEND=noninteractive extrepo enable {repo_name}"),
        )?;
        report.enabled_extrepos.push(repo_name.clone());
    }

    // Refresh already-enabled extrepo metadata and keys before `apt-get update` (warn-only on failure).
    for repo_name in &plan.debian_extrepos {
        if !missing_extrepos.contains(repo_name) {
            on_progress(&format!("updating extrepo {repo_name}"));
            let cmd = format!("DEBIAN_FRONTEND=noninteractive extrepo update {repo_name}");
            let output = wsl.run_shell(FileOwner::Root, wsl_user, &cmd)?;
            if output.success() {
                report.updated_extrepos.push(repo_name.clone());
            } else {
                eprintln!(
                    "Warning: `extrepo update {repo_name}` failed (exit {}): {}; continuing",
                    output.status_code,
                    output.stderr_str().trim()
                );
                report.failed_extrepo_updates.push(repo_name.clone());
            }
        }
    }

    // 3. Refresh apt metadata across all enabled repositories.
    on_progress("running apt-get update");
    run_root_shell(
        wsl,
        wsl_user,
        "DEBIAN_FRONTEND=noninteractive apt-get update",
    )?;

    // 4. Install remaining missing packages from `extrepo` and user extras.
    let missing_main: Vec<String> = plan
        .debian_apt
        .iter()
        .filter(|p| !installed_set.contains(*p))
        .cloned()
        .collect();
    if !missing_main.is_empty() {
        on_progress(&format!(
            "installing {} managed package(s)",
            missing_main.len()
        ));
        run_root_shell(
            wsl,
            wsl_user,
            &format!(
                "DEBIAN_FRONTEND=noninteractive apt-get install -y {DPKG_NONINTERACTIVE_OPTS} {}",
                missing_main.join(" ")
            ),
        )?;
        report.installed_packages.extend(missing_main);
    }

    // 5. Mark all managed packages manual so `apt autoremove` preserves them.
    if !all_desired.is_empty() {
        run_root_shell(
            wsl,
            wsl_user,
            &format!("apt-mark manual {}", all_desired.join(" ")),
        )?;
    }

    // 6. Upgrade installed apt packages cleanly without overwriting local config prompts.
    on_progress("checking and upgrading apt packages");
    let upgradable_before = simulate_apt_upgrades(wsl, wsl_user)?;
    run_root_shell(
        wsl,
        wsl_user,
        &format!("DEBIAN_FRONTEND=noninteractive apt-get upgrade -y {DPKG_NONINTERACTIVE_OPTS}"),
    )?;
    report.upgraded_packages = upgradable_before;

    Ok(report)
}

fn run_root_shell<R: CommandRunner>(
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
    command: &str,
) -> Result<()> {
    let output = wsl.run_shell(FileOwner::Root, wsl_user, command)?;
    output.ensure_success("wsl.exe apt/extrepo")
}

fn query_installed_packages<R: CommandRunner>(
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
    packages: &[String],
) -> Result<HashSet<String>> {
    if packages.is_empty() {
        return Ok(HashSet::new());
    }
    let cmd = format!(
        "dpkg-query -W -f='${{Package}}:${{db:Status-Status}}\\n' {} 2>/dev/null || true",
        packages.join(" ")
    );
    let output = wsl.run_shell(FileOwner::Root, wsl_user, &cmd)?;
    output.ensure_success("wsl.exe dpkg-query")?;

    let mut installed = HashSet::new();
    for line in output.stdout_str().lines() {
        if let Some((pkg, status)) = line.trim().split_once(':') {
            if status == "installed" {
                installed.insert(pkg.to_string());
            }
        }
    }
    Ok(installed)
}

fn find_missing_extrepos<R: CommandRunner>(
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
    extrepos: &[String],
) -> Result<Vec<String>> {
    if extrepos.is_empty() {
        return Ok(Vec::new());
    }
    let checks: Vec<String> = extrepos
        .iter()
        .map(|name| {
            format!(
                "if [ ! -f /etc/apt/sources.list.d/extrepo_{name}.sources ] || grep -qi '^Enabled:[[:space:]]*no' /etc/apt/sources.list.d/extrepo_{name}.sources; then printf '%s\\n' '{name}'; fi"
            )
        })
        .collect();
    let output = wsl.run_shell(FileOwner::Root, wsl_user, &checks.join("; "))?;
    output.ensure_success("wsl.exe check extrepos")?;
    Ok(output
        .stdout_str()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn simulate_apt_upgrades<R: CommandRunner>(
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
) -> Result<Vec<String>> {
    let output = wsl.run_shell(
        FileOwner::Root,
        wsl_user,
        "apt-get --simulate upgrade 2>/dev/null || true",
    )?;
    output.ensure_success("wsl.exe apt-get --simulate upgrade")?;
    let mut pkgs = Vec::new();
    for line in output.stdout_str().lines() {
        if let Some(rest) = line.strip_prefix("Inst ") {
            if let Some(pkg) = rest.split_whitespace().next() {
                pkgs.push(pkg.to_string());
            }
        }
    }
    Ok(pkgs)
}
