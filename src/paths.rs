use std::path::{Path, PathBuf};

/// Local Envium directory layout strictly contained under %USERPROFILE%\.envium.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnviumPaths {
    pub root: PathBuf,
    pub bin_dir: PathBuf,
    pub exe_path: PathBuf,
    pub old_exe_path: PathBuf,
    pub config_path: PathBuf,
    pub repo_dir: PathBuf,
    pub backups_dir: PathBuf,
}

impl EnviumPaths {
    /// Builds the standard layout beneath `<home>/.envium`.
    pub fn from_home(home: impl AsRef<Path>) -> Self {
        let root = home.as_ref().join(".envium");
        let bin_dir = root.join("bin");
        Self {
            exe_path: bin_dir.join("envium.exe"),
            old_exe_path: bin_dir.join("envium.exe.old"),
            config_path: root.join("config.toml"),
            repo_dir: root.join("repo"),
            backups_dir: root.join("backups"),
            bin_dir,
            root,
        }
    }

    /// Creates the core directories if they do not exist yet.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        std::fs::create_dir_all(&self.bin_dir)?;
        std::fs::create_dir_all(&self.backups_dir)?;
        Ok(())
    }

    /// Returns the path to `envium.toml` inside the cloned repository.
    pub fn manifest_path(&self) -> PathBuf {
        self.repo_dir.join("envium.toml")
    }
}

/// Well-known Windows user profile directories used as file deployment roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsDirs {
    pub user_profile: PathBuf,
    pub appdata: PathBuf,
    pub local_appdata: PathBuf,
}
