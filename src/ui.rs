use std::io::IsTerminal;
use std::time::{Duration, Instant};

use console::Style;
use indicatif::{ProgressBar, ProgressStyle};

use crate::cli::ColorChoice;
use crate::error::EnviumError;

/// Shared terminal UI configuration controlling ANSI colors, verbosity, progress, and JSON output.
#[derive(Debug, Clone)]
pub struct Ui {
    pub color: bool,
    pub verbose: bool,
    pub json: bool,
    pub is_tty_stderr: bool,
}

impl Ui {
    /// Builds UI settings from CLI flags and terminal / `NO_COLOR` environment detection.
    pub fn new(choice: ColorChoice, verbose: bool, json: bool) -> Self {
        let is_tty_stdout = std::io::stdout().is_terminal();
        let is_tty_stderr = std::io::stderr().is_terminal();
        let no_color = std::env::var_os("NO_COLOR").is_some()
            || std::env::var("CLICOLOR").ok().as_deref() == Some("0");

        let color = if json {
            false
        } else {
            match choice {
                ColorChoice::Always => true,
                ColorChoice::Never => false,
                ColorChoice::Auto => is_tty_stdout && !no_color,
            }
        };

        Self {
            color,
            verbose,
            json,
            is_tty_stderr,
        }
    }

    /// Returns a plain, non-TTY UI suitable for deterministic unit and integration tests.
    pub fn plain() -> Self {
        Self {
            color: false,
            verbose: false,
            json: false,
            is_tty_stderr: false,
        }
    }

    /// Resolves color enablement cleanly from an explicit choice and mock TTY/`NO_COLOR` flags.
    pub fn resolve_color(choice: ColorChoice, is_tty: bool, no_color: bool, json: bool) -> bool {
        if json {
            return false;
        }
        match choice {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => is_tty && !no_color,
        }
    }

    pub fn ok_tag(&self) -> String {
        self.paint("[OK]  ", Style::new().green().bold())
    }

    pub fn warn_tag(&self) -> String {
        self.paint("[WARN]", Style::new().yellow().bold())
    }

    pub fn fail_tag(&self) -> String {
        self.paint("[FAIL]", Style::new().red().bold())
    }

    pub fn heading(&self, text: &str) -> String {
        self.paint(text, Style::new().cyan().bold())
    }

    pub fn dim(&self, text: &str) -> String {
        self.paint(text, Style::new().dim())
    }

    pub fn create_label(&self, text: &str) -> String {
        self.paint(text, Style::new().green().bold())
    }

    pub fn update_label(&self, text: &str) -> String {
        self.paint(text, Style::new().yellow().bold())
    }

    pub fn delete_label(&self, text: &str) -> String {
        self.paint(text, Style::new().red().bold())
    }

    /// Formats unified diff lines with standard ANSI colors when styling is enabled.
    pub fn format_diff(&self, diff: &str) -> String {
        if !self.color {
            return diff.to_string();
        }
        let mut out = String::with_capacity(diff.len() + 64);
        for chunk in diff.split_inclusive('\n') {
            let line = chunk.trim_end_matches('\n');
            let has_nl = chunk.ends_with('\n');
            let styled = if line.starts_with("+++") || line.starts_with("---") {
                self.paint(line, Style::new().bold())
            } else if line.starts_with("@@") {
                self.paint(line, Style::new().cyan())
            } else if line.starts_with('+') {
                self.paint(line, Style::new().green())
            } else if line.starts_with('-') {
                self.paint(line, Style::new().red())
            } else {
                line.to_string()
            };
            out.push_str(&styled);
            if has_nl {
                out.push('\n');
            }
        }
        out
    }

    /// Starts a phase indicator (animated spinner on interactive stderr, concise lines otherwise).
    pub fn start_step(&self, label: &str) -> StepSpinner {
        if self.json {
            return StepSpinner::Silent;
        }
        if self.is_tty_stderr && !self.verbose {
            let pb = ProgressBar::new_spinner();
            let style = ProgressStyle::with_template("{spinner:.cyan} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner())
                .tick_strings(&["-", "\\", "|", "/", "*"]);
            pb.set_style(style);
            pb.set_message(label.to_string());
            pb.enable_steady_tick(Duration::from_millis(100));
            return StepSpinner::Spinner {
                bar: pb,
                label: label.to_string(),
                started: Instant::now(),
                finished: false,
            };
        }
        eprintln!("==> {label}...");
        StepSpinner::Plain {
            label: label.to_string(),
            started: Instant::now(),
            finished: false,
        }
    }

    /// Prints an error and, when applicable, a contextual next-step hint to stderr.
    pub fn print_error(&self, err: &EnviumError) {
        let prefix = self.paint("Error:", Style::new().red().bold());
        eprintln!("{prefix} {err}");
        if let Some(hint) = error_hint(err) {
            let hint_prefix = self.paint("Hint:", Style::new().cyan().bold());
            eprintln!("{hint_prefix} {hint}");
        }
    }

    fn paint(&self, text: &str, style: Style) -> String {
        style.force_styling(self.color).apply_to(text).to_string()
    }
}

/// Returns a helpful recovery hint for common `EnviumError` variants.
pub fn error_hint(err: &EnviumError) -> Option<&'static str> {
    match err {
        EnviumError::ConfigNotFound(_) => {
            Some("Run `envium init` to initialize ~/.envium/config.toml.")
        }
        EnviumError::ManifestNotFound(_) => {
            Some("Ensure ~/.envium/repo contains envium.toml (run `envium init` or `envium apply --pull`).")
        }
        EnviumError::InvalidManifest { .. } => {
            Some("Check envium.toml syntax/schema and verify with `envium apply --check`.")
        }
        EnviumError::WslRebootRequired(_) => {
            Some("Complete any pending Windows/WSL restart and re-run `envium init`.")
        }
        EnviumError::SshAgentVerification { .. } => {
            Some("Verify your SSH agent (e.g. 1Password SSH Agent) and run `envium doctor`.")
        }
        EnviumError::CommandFailed { program, .. } if program.contains("pull") => {
            Some("Inspect ~/.envium/repo with `git -C ~/.envium/repo status` before retrying.")
        }
        EnviumError::CommandFailed { .. } => {
            Some("Run `envium doctor` or re-run with `-v` for detailed diagnostics.")
        }
        EnviumError::HookFailed { .. } => {
            Some("Check the failing hook command in envium.toml or run it manually.")
        }
        _ => None,
    }
}

/// Guarded progress indicator that automatically cleans up on early return or error.
pub enum StepSpinner {
    Silent,
    Spinner {
        bar: ProgressBar,
        label: String,
        started: Instant,
        finished: bool,
    },
    Plain {
        label: String,
        started: Instant,
        finished: bool,
    },
}

impl StepSpinner {
    pub fn set_message(&self, msg: &str) {
        match self {
            Self::Silent => {}
            Self::Spinner { bar, .. } => bar.set_message(msg.to_string()),
            Self::Plain { .. } => eprintln!("  - {msg}"),
        }
    }

    pub fn finish_ok(mut self) {
        match &mut self {
            Self::Silent => {}
            Self::Spinner {
                bar,
                label,
                started,
                finished,
            } => {
                *finished = true;
                bar.finish_and_clear();
                eprintln!("==> {label} done ({:.1}s)", started.elapsed().as_secs_f32());
            }
            Self::Plain {
                label,
                started,
                finished,
            } => {
                *finished = true;
                let elapsed = started.elapsed();
                if elapsed.as_secs() >= 1 {
                    eprintln!("==> {label} done ({:.1}s)", elapsed.as_secs_f32());
                }
            }
        }
    }
}

impl Drop for StepSpinner {
    fn drop(&mut self) {
        if let Self::Spinner {
            bar,
            finished: false,
            ..
        } = self
        {
            bar.finish_and_clear();
        }
    }
}
