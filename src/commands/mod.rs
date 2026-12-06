pub mod apply;
pub mod doctor;
pub mod init;
pub mod update;

pub(crate) const WINDOWS_REPO_SSH_COMMAND: &str = "C:/Windows/System32/OpenSSH/ssh.exe";

pub(crate) fn resolve_git_program() -> &'static str {
    #[cfg(windows)]
    {
        const DEFAULT_WIN_GIT: &str = r"C:\Program Files\Git\cmd\git.exe";
        if std::path::Path::new(DEFAULT_WIN_GIT).is_file() {
            return DEFAULT_WIN_GIT;
        }
    }
    "git.exe"
}
