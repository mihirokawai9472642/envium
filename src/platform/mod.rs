pub mod windows;

pub use windows::append_windows_path_entry;

use std::path::Path;
use std::sync::Mutex;

use crate::error::Result;
use crate::paths::WindowsDirs;

/// Platform operations scoped to the Windows host.
pub trait WindowsPlatform: Send + Sync {
    fn windows_dirs(&self) -> Result<WindowsDirs>;
    fn user_path_contains(&self, dir: &Path) -> Result<bool>;
    fn ensure_user_path_contains(&self, dir: &Path) -> Result<bool>;
    fn ssh_agent_pipe_exists(&self) -> bool;
    fn configure_openssh_agent_service(&self, enabled: bool) -> Result<()>;
}

/// Returns the default host implementation for the current compile target.
pub fn default_platform() -> windows::NativeWindowsPlatform {
    windows::NativeWindowsPlatform
}

/// In-memory mock implementation of `WindowsPlatform` for unit and integration tests.
#[derive(Debug)]
pub struct MockWindowsPlatform {
    pub dirs: WindowsDirs,
    pub path_entries: Mutex<Vec<String>>,
    pub pipe_exists: Mutex<bool>,
    pub service_calls: Mutex<Vec<bool>>,
    pub service_error: Mutex<Option<String>>,
}

impl MockWindowsPlatform {
    pub fn new(dirs: WindowsDirs) -> Self {
        Self {
            dirs,
            path_entries: Mutex::new(Vec::new()),
            pipe_exists: Mutex::new(true),
            service_calls: Mutex::new(Vec::new()),
            service_error: Mutex::new(None),
        }
    }

    pub fn set_pipe_exists(&self, exists: bool) {
        *self.pipe_exists.lock().unwrap() = exists;
    }

    pub fn service_calls(&self) -> Vec<bool> {
        self.service_calls.lock().unwrap().clone()
    }
}

impl WindowsPlatform for MockWindowsPlatform {
    fn windows_dirs(&self) -> Result<WindowsDirs> {
        Ok(self.dirs.clone())
    }

    fn user_path_contains(&self, dir: &Path) -> Result<bool> {
        let candidate = dir.to_string_lossy();
        let entries = self.path_entries.lock().unwrap();
        Ok(append_windows_path_entry(&entries.join(";"), &candidate).is_none())
    }

    fn ensure_user_path_contains(&self, dir: &Path) -> Result<bool> {
        let candidate = dir.to_string_lossy().into_owned();
        let mut entries = self.path_entries.lock().unwrap();
        if entries
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&candidate))
        {
            return Ok(false);
        }
        entries.push(candidate);
        Ok(true)
    }

    fn ssh_agent_pipe_exists(&self) -> bool {
        *self.pipe_exists.lock().unwrap()
    }

    fn configure_openssh_agent_service(&self, enabled: bool) -> Result<()> {
        self.service_calls.lock().unwrap().push(enabled);
        if let Some(msg) = self.service_error.lock().unwrap().clone() {
            return Err(crate::error::EnviumError::Platform(msg));
        }
        Ok(())
    }
}
