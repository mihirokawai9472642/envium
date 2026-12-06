use std::collections::HashSet;
use std::path::Path;

use serde::Serialize;

use crate::error::{EnviumError, Result};
use crate::manifest::{normalize_slashes, FileTarget, HookSpec, HookWhen};
use crate::runner::{CommandRunner, CommandSpec};
use crate::ui::Ui;
use crate::wsl::WslClient;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HooksReport {
    pub executed: Vec<String>,
    pub planned: Vec<String>,
    pub skipped: Vec<String>,
    pub outputs: Vec<(String, String)>,
}

/// Determines whether a hook should trigger based on `when` and `watch`.
pub fn should_run_hook(hook: &HookSpec, changed_sources: &HashSet<String>) -> bool {
    match hook.when {
        HookWhen::Always => true,
        HookWhen::OnChange => {
            if hook.watch.is_empty() {
                !changed_sources.is_empty()
            } else {
                hook.watch.iter().any(|w| {
                    let norm = normalize_slashes(w);
                    changed_sources.contains(&norm)
                        || (norm.ends_with('/')
                            && changed_sources.iter().any(|src| src.starts_with(&norm)))
                })
            }
        }
    }
}

/// Evaluates and runs matching `[[hooks]]` sequentially using plain output.
pub fn run_hooks<R: CommandRunner>(
    hooks: &[HookSpec],
    changed_sources: &HashSet<String>,
    repo_dir: &Path,
    runner: &R,
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
    check_only: bool,
) -> Result<HooksReport> {
    let ui = Ui::plain();
    run_hooks_with_ui(
        hooks,
        changed_sources,
        repo_dir,
        runner,
        wsl,
        wsl_user,
        check_only,
        &ui,
    )
}

/// Evaluates and runs matching `[[hooks]]` sequentially with UI progress reporting.
#[allow(clippy::too_many_arguments)]
pub fn run_hooks_with_ui<R: CommandRunner>(
    hooks: &[HookSpec],
    changed_sources: &HashSet<String>,
    repo_dir: &Path,
    runner: &R,
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
    check_only: bool,
    ui: &Ui,
) -> Result<HooksReport> {
    let mut report = HooksReport::default();

    for hook in hooks {
        if !should_run_hook(hook, changed_sources) {
            report.skipped.push(hook.name.clone());
            continue;
        }

        if check_only {
            report.planned.push(hook.name.clone());
            continue;
        }

        let spinner = ui.start_step(&format!("Running hook: {}", hook.name));
        let output = match hook.target {
            FileTarget::Debian => wsl.run_shell(hook.user, wsl_user, &hook.command)?,
            FileTarget::Windows => runner.run(
                &CommandSpec::new("powershell.exe")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-ExecutionPolicy",
                        "Bypass",
                        "-Command",
                        &hook.command,
                    ])
                    .cwd(repo_dir),
            )?,
        };

        if !output.success() {
            let stderr = output.stderr_str();
            let stdout = output.stdout_str();
            let detail = if !stderr.trim().is_empty() {
                stderr.trim().to_string()
            } else if !stdout.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                "no output".to_string()
            };
            return Err(EnviumError::HookFailed {
                name: hook.name.clone(),
                reason: format!("exit code {}: {detail}", output.status_code),
            });
        }

        spinner.finish_ok();
        let stdout = output.stdout_str();
        if !stdout.trim().is_empty() {
            report.outputs.push((hook.name.clone(), stdout));
        }
        report.executed.push(hook.name.clone());
    }

    Ok(report)
}
