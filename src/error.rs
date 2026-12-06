use std::path::PathBuf;
use thiserror::Error;

/// Domain errors returned by Envium operations.
#[derive(Debug, Error)]
pub enum EnviumError {
    #[error("configuration not found at {0}; run `envium init` first")]
    ConfigNotFound(PathBuf),

    #[error("invalid configuration in {path}: {message}")]
    InvalidConfig { path: PathBuf, message: String },

    #[error("manifest not found at {0}")]
    ManifestNotFound(PathBuf),

    #[error("invalid manifest in {path}: {message}")]
    InvalidManifest { path: PathBuf, message: String },

    #[error("unsafe path traversal or invalid relative path: {0}")]
    UnsafePath(String),

    #[error(
        "unmapped file under managed directory: {0} (use a convention directory or add [[files]])"
    )]
    UnmappedFile(String),

    #[error("command `{program}` failed with exit code {code}: {stderr}")]
    CommandFailed {
        program: String,
        code: i32,
        stderr: String,
    },

    #[error("WSL reboot required: {0}")]
    WslRebootRequired(String),

    #[error("SSH agent verification failed for {provider}: {reason}")]
    SshAgentVerification { provider: String, reason: String },

    #[error("self-update checksum mismatch for {asset}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        asset: String,
        expected: String,
        actual: String,
    },

    #[error("no published GitHub release found for {0}")]
    NoReleasePublished(String),

    #[error("hook `{name}` failed: {reason}")]
    HookFailed { name: String, reason: String },

    #[error("platform operation is unsupported on this OS: {0}")]
    UnsupportedPlatform(String),

    #[error("HTTP request failed: {0}")]
    Http(String),

    #[error("invalid version `{raw}`: {reason}")]
    InvalidVersion { raw: String, reason: String },

    #[error("interactive prompt failed: {0}")]
    Prompt(String),

    #[error("platform operation failed: {0}")]
    Platform(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, EnviumError>;
