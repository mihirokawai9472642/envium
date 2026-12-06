use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;

use crate::error::{EnviumError, Result};

/// Specification for an external command invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub stdin: Option<Vec<u8>>,
    pub cwd: Option<PathBuf>,
}

impl CommandSpec {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            stdin: None,
            cwd: None,
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn stdin_bytes(mut self, bytes: Vec<u8>) -> Self {
        self.stdin = Some(bytes);
        self
    }

    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }
}

/// Captured result of running an external command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub status_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.status_code == 0
    }

    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_str(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// Converts a non-zero exit status into `EnviumError::CommandFailed`.
    pub fn ensure_success(&self, program: &str) -> Result<()> {
        if self.success() {
            Ok(())
        } else {
            Err(EnviumError::CommandFailed {
                program: program.to_string(),
                code: self.status_code,
                stderr: self.stderr_str().trim().to_string(),
            })
        }
    }
}

/// Abstraction over process execution so OS boundaries can be tested deterministically.
pub trait CommandRunner: Send + Sync {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput>;
}

impl<R: CommandRunner + ?Sized> CommandRunner for &R {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput> {
        (**self).run(spec)
    }
}

/// Production `CommandRunner` backed by `std::process::Command`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args);
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        if let Some(dir) = &spec.cwd {
            cmd.current_dir(dir);
        }
        if spec.stdin.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn()?;
        let writer_handle = if let Some(input) = &spec.stdin {
            child.stdin.take().map(|mut child_stdin| {
                let bytes = input.clone();
                std::thread::spawn(move || -> std::io::Result<()> {
                    match child_stdin.write_all(&bytes) {
                        Ok(()) => Ok(()),
                        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                        Err(err) => Err(err),
                    }
                })
            })
        } else {
            None
        };
        let output = child.wait_with_output()?;
        if let Some(handle) = writer_handle {
            handle
                .join()
                .map_err(|_| std::io::Error::other("stdin writer thread panicked"))??;
        }
        Ok(CommandOutput {
            status_code: output.status.code().unwrap_or(-1),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

/// Deterministic mock runner for unit and integration tests.
#[derive(Debug, Default)]
pub struct MockRunner {
    recorded: Mutex<Vec<CommandSpec>>,
    responses: Mutex<VecDeque<Result<CommandOutput>>>,
}

impl MockRunner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_ok(&self, stdout: impl AsRef<[u8]>) {
        self.push_status(0, stdout, b"");
    }

    pub fn push_status(
        &self,
        status_code: i32,
        stdout: impl AsRef<[u8]>,
        stderr: impl AsRef<[u8]>,
    ) {
        self.responses.lock().unwrap().push_back(Ok(CommandOutput {
            status_code,
            stdout: stdout.as_ref().to_vec(),
            stderr: stderr.as_ref().to_vec(),
        }));
    }

    pub fn push_err(&self, err: EnviumError) {
        self.responses.lock().unwrap().push_back(Err(err));
    }

    pub fn recorded(&self) -> Vec<CommandSpec> {
        self.recorded.lock().unwrap().clone()
    }
}

impl CommandRunner for MockRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput> {
        self.recorded.lock().unwrap().push(spec.clone());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Ok(CommandOutput {
                    status_code: 0,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            })
    }
}
