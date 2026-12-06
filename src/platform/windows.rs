use std::path::Path;

#[cfg(not(windows))]
use crate::error::EnviumError;
use crate::error::Result;
use crate::paths::WindowsDirs;
use crate::platform::WindowsPlatform;

#[derive(Debug, Default, Clone, Copy)]
pub struct NativeWindowsPlatform;

/// Appends `dir` to a semicolon-separated Windows `PATH` value if not already present.
///
/// Comparison ignores trailing `\`/`/` separators and ASCII casing. Returns `None` when
/// no change is required.
pub fn append_windows_path_entry(current: &str, dir: &str) -> Option<String> {
    let trimmed_dir = dir.trim();
    if trimmed_dir.is_empty() {
        return None;
    }
    let target_norm = normalize_win_path_key(trimmed_dir);
    let mut entries: Vec<String> = current
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    if entries
        .iter()
        .any(|entry| normalize_win_path_key(entry).eq_ignore_ascii_case(&target_norm))
    {
        return None;
    }

    entries.push(trimmed_dir.to_string());
    Some(entries.join(";"))
}

fn normalize_win_path_key(raw: &str) -> String {
    raw.trim().trim_end_matches(['\\', '/']).to_string()
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::io::ErrorKind;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
    };

    use crate::error::{EnviumError, Result};
    use crate::paths::WindowsDirs;

    pub fn windows_dirs() -> Result<WindowsDirs> {
        let user_profile = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .ok_or_else(|| EnviumError::Platform("USERPROFILE is not set".to_string()))?;
        let appdata = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| user_profile.join("AppData").join("Roaming"));
        let local_appdata = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| user_profile.join("AppData").join("Local"));
        Ok(WindowsDirs {
            user_profile,
            appdata,
            local_appdata,
        })
    }

    pub fn user_path_contains(dir: &Path) -> Result<bool> {
        let target = dir.to_string_lossy();
        let subkey = to_wide("Environment");
        let value_name = to_wide("Path");
        let mut hkey: HKEY = std::ptr::null_mut();

        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if status != ERROR_SUCCESS {
            return Err(EnviumError::Platform(format!(
                "RegOpenKeyExW(HKCU\\Environment) failed with code {status}"
            )));
        }

        let result = (|| -> Result<bool> {
            let current = read_reg_string(hkey, &value_name)?;
            Ok(super::append_windows_path_entry(&current, &target).is_none())
        })();

        unsafe {
            RegCloseKey(hkey);
        }
        result
    }

    pub fn ensure_user_path_contains(dir: &Path) -> Result<bool> {
        let target = dir.to_string_lossy().into_owned();

        let subkey = to_wide("Environment");
        let value_name = to_wide("Path");
        let mut hkey: HKEY = std::ptr::null_mut();

        let status = unsafe { RegCreateKeyW(HKEY_CURRENT_USER, subkey.as_ptr(), &mut hkey) };
        if status != ERROR_SUCCESS {
            return Err(EnviumError::Platform(format!(
                "RegCreateKeyW(HKCU\\Environment) failed with code {status}"
            )));
        }

        let result = (|| -> Result<bool> {
            let current = read_reg_string(hkey, &value_name)?;
            let Some(updated) = super::append_windows_path_entry(&current, &target) else {
                return Ok(false);
            };
            let wide = to_wide(&updated);
            let byte_len = u32::try_from(wide.len() * std::mem::size_of::<u16>())
                .map_err(|_| EnviumError::Platform("PATH exceeds u32 registry length".into()))?;
            let set_status = unsafe {
                RegSetValueExW(
                    hkey,
                    value_name.as_ptr(),
                    0,
                    REG_EXPAND_SZ,
                    wide.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            if set_status != ERROR_SUCCESS {
                return Err(EnviumError::Platform(format!(
                    "RegSetValueExW(Path) failed with code {set_status}"
                )));
            }

            let env_wide = to_wide("Environment");
            unsafe {
                SendMessageTimeoutW(
                    HWND_BROADCAST,
                    WM_SETTINGCHANGE,
                    0,
                    env_wide.as_ptr() as isize,
                    SMTO_ABORTIFHUNG,
                    5000,
                    std::ptr::null_mut(),
                );
            }
            Ok(true)
        })();

        unsafe {
            RegCloseKey(hkey);
        }
        result
    }

    pub fn ssh_agent_pipe_exists() -> bool {
        // On Windows, busy Named Pipes (ERROR_PIPE_BUSY) or access checks return non-NotFound errors,
        // meaning the pipe object itself exists even when metadata() cannot open a read handle.
        match std::fs::metadata(r"\\.\pipe\openssh-ssh-agent") {
            Ok(_) => true,
            Err(err) => err.kind() != ErrorKind::NotFound,
        }
    }

    pub fn configure_openssh_agent_service(enabled: bool) -> Result<()> {
        let query = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$s = Get-Service -Name ssh-agent -ErrorAction SilentlyContinue; if ($null -eq $s) { Write-Output 'MISSING' } else { Write-Output \"$($s.StartType)|$($s.Status)\" }",
            ])
            .output()?;
        if !query.status.success() {
            let stderr = String::from_utf8_lossy(&query.stderr);
            return Err(EnviumError::SshAgentVerification {
                provider: "openssh".to_string(),
                reason: format!("failed to query ssh-agent service: {}", stderr.trim()),
            });
        }

        let state = String::from_utf8_lossy(&query.stdout).trim().to_string();
        if state == "MISSING" {
            if !enabled {
                return Ok(());
            }
            return Err(EnviumError::SshAgentVerification {
                provider: "openssh".to_string(),
                reason: "Windows ssh-agent service is not installed. Install the Windows OpenSSH Client optional feature (or run in an elevated PowerShell: `Add-WindowsCapability -Online -Name OpenSSH.Client~~~~0.0.1.0`), then re-run `envium init`.".to_string(),
            });
        }
        let mut parts = state.split('|');
        let start_type = parts.next().unwrap_or("");
        let status = parts.next().unwrap_or("");

        if enabled
            && start_type.eq_ignore_ascii_case("Automatic")
            && status.eq_ignore_ascii_case("Running")
        {
            return Ok(());
        }
        if !enabled
            && status.eq_ignore_ascii_case("Stopped")
            && (start_type.eq_ignore_ascii_case("Disabled")
                || start_type.eq_ignore_ascii_case("Manual"))
        {
            return Ok(());
        }

        let script = if enabled {
            "Set-Service -Name ssh-agent -StartupType Automatic; Start-Service -Name ssh-agent"
        } else {
            "Stop-Service -Name ssh-agent -Force -ErrorAction SilentlyContinue; Set-Service -Name ssh-agent -StartupType Disabled"
        };
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()?;
        if output.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(EnviumError::SshAgentVerification {
            provider: "openssh".to_string(),
            reason: format!(
                "unable to configure Windows ssh-agent service (administrator privileges may be required): {stderr}. Run in an elevated PowerShell: `{script}`"
            ),
        })
    }

    fn read_reg_string(hkey: HKEY, value_name: &[u16]) -> Result<String> {
        let mut reg_type: u32 = 0;
        let mut byte_len: u32 = 0;
        let query_len = unsafe {
            RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                std::ptr::null_mut(),
                &mut reg_type,
                std::ptr::null_mut(),
                &mut byte_len,
            )
        };
        if query_len == ERROR_FILE_NOT_FOUND {
            return Ok(String::new());
        }
        if query_len != ERROR_SUCCESS {
            return Err(EnviumError::Platform(format!(
                "RegQueryValueExW(Path) length check failed with code {query_len}"
            )));
        }
        if byte_len == 0 {
            return Ok(String::new());
        }

        let u16_len = (byte_len as usize).div_ceil(2);
        let mut buf = vec![0u16; u16_len];
        let query_data = unsafe {
            RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                std::ptr::null_mut(),
                &mut reg_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut byte_len,
            )
        };
        if query_data != ERROR_SUCCESS {
            return Err(EnviumError::Platform(format!(
                "RegQueryValueExW(Path) read failed with code {query_data}"
            )));
        }
        let actual_u16 = (byte_len as usize) / 2;
        buf.truncate(actual_u16);
        while buf.last() == Some(&0) {
            buf.pop();
        }
        Ok(String::from_utf16_lossy(&buf))
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }
}

impl WindowsPlatform for NativeWindowsPlatform {
    fn windows_dirs(&self) -> Result<WindowsDirs> {
        #[cfg(windows)]
        {
            imp::windows_dirs()
        }
        #[cfg(not(windows))]
        {
            Err(EnviumError::UnsupportedPlatform(
                "windows_dirs requires Windows".to_string(),
            ))
        }
    }

    fn user_path_contains(&self, dir: &Path) -> Result<bool> {
        #[cfg(windows)]
        {
            imp::user_path_contains(dir)
        }
        #[cfg(not(windows))]
        {
            let _ = dir;
            Err(EnviumError::UnsupportedPlatform(
                "Windows user PATH checks require Windows".to_string(),
            ))
        }
    }

    fn ensure_user_path_contains(&self, dir: &Path) -> Result<bool> {
        #[cfg(windows)]
        {
            imp::ensure_user_path_contains(dir)
        }
        #[cfg(not(windows))]
        {
            let _ = dir;
            Err(EnviumError::UnsupportedPlatform(
                "Windows user PATH updates require Windows".to_string(),
            ))
        }
    }

    fn ssh_agent_pipe_exists(&self) -> bool {
        #[cfg(windows)]
        {
            imp::ssh_agent_pipe_exists()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn configure_openssh_agent_service(&self, enabled: bool) -> Result<()> {
        #[cfg(windows)]
        {
            imp::configure_openssh_agent_service(enabled)
        }
        #[cfg(not(windows))]
        {
            let _ = enabled;
            Err(EnviumError::UnsupportedPlatform(
                "Windows ssh-agent service management requires Windows".to_string(),
            ))
        }
    }
}
