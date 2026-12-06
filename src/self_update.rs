use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{EnviumError, Result};
use crate::paths::EnviumPaths;

pub const GITHUB_REPO: &str = "mihirokawai9472642/envium";
pub const RELEASE_ASSET_NAME: &str = "envium-x86_64-pc-windows-gnu.exe";
pub const CHECKSUM_ASSET_NAME: &str = "SHA256SUMS";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseMetadata {
    pub tag_name: String,
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SelfUpdateStatus {
    UpToDate { current: String },
    UpdateAvailable { current: String, latest: String },
    Updated { from: String, to: String },
    NoReleasePublished,
    CheckFailed { reason: String },
}

pub trait ReleaseFetcher {
    fn fetch_latest_release(&self, repo: &str) -> Result<ReleaseMetadata>;
    fn download_text(&self, url: &str) -> Result<String>;
    fn download_to_file_with_sha256(&self, url: &str, dest: &Path) -> Result<String>;
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseApi {
    tag_name: String,
    assets: Vec<GitHubAssetApi>,
}

#[derive(Debug, Deserialize)]
struct GitHubAssetApi {
    name: String,
    browser_download_url: String,
}

/// Production release fetcher backed by `ureq` 3 + `rustls`.
pub struct GitHubReleaseFetcher {
    agent: ureq::Agent,
}

impl Default for GitHubReleaseFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl GitHubReleaseFetcher {
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .timeout_recv_body(Some(Duration::from_secs(300)))
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
        }
    }
}

impl ReleaseFetcher for GitHubReleaseFetcher {
    fn fetch_latest_release(&self, repo: &str) -> Result<ReleaseMetadata> {
        let url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let response = self
            .agent
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", concat!("envium/", env!("CARGO_PKG_VERSION")))
            .call();

        let mut resp = match response {
            Ok(resp) => resp,
            Err(ureq::Error::StatusCode(404)) => {
                return Err(EnviumError::NoReleasePublished(repo.to_string()));
            }
            Err(err) => {
                return Err(EnviumError::Http(format!(
                    "GitHub API request failed: {err}"
                )))
            }
        };

        let parsed: GitHubReleaseApi = resp
            .body_mut()
            .read_json()
            .map_err(|err| EnviumError::Http(format!("invalid GitHub release JSON: {err}")))?;

        Ok(ReleaseMetadata {
            tag_name: parsed.tag_name,
            assets: parsed
                .assets
                .into_iter()
                .map(|a| ReleaseAsset {
                    name: a.name,
                    download_url: a.browser_download_url,
                })
                .collect(),
        })
    }

    fn download_text(&self, url: &str) -> Result<String> {
        let mut resp = self
            .agent
            .get(url)
            .header("User-Agent", concat!("envium/", env!("CARGO_PKG_VERSION")))
            .call()
            .map_err(|err| EnviumError::Http(format!("download failed for {url}: {err}")))?;

        resp.body_mut()
            .read_to_string()
            .map_err(|err| EnviumError::Http(format!("failed reading {url}: {err}")))
    }

    fn download_to_file_with_sha256(&self, url: &str, dest: &Path) -> Result<String> {
        let mut resp = self
            .agent
            .get(url)
            .header("User-Agent", concat!("envium/", env!("CARGO_PKG_VERSION")))
            .call()
            .map_err(|err| EnviumError::Http(format!("download failed for {url}: {err}")))?;

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut reader = resp.body_mut().as_reader();
        let mut file = File::create(dest)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let read = reader.read(&mut buf)?;
            if read == 0 {
                break;
            }
            file.write_all(&buf[..read])?;
            hasher.update(&buf[..read]);
        }
        file.flush()?;
        Ok(hex::encode(hasher.finalize()))
    }
}

/// Removes a stale `.exe.old` left behind by a previous self-update.
pub fn cleanup_old_binary(old_exe_path: &Path) {
    if old_exe_path.exists() {
        let _ = fs::remove_file(old_exe_path);
    }
}

/// Checks for or performs a self-update of `envium.exe` from GitHub Releases.
pub fn run_self_update(
    paths: &EnviumPaths,
    current_version: &str,
    fetcher: &dyn ReleaseFetcher,
    check_only: bool,
) -> Result<SelfUpdateStatus> {
    let release = match fetcher.fetch_latest_release(GITHUB_REPO) {
        Ok(meta) => meta,
        Err(EnviumError::NoReleasePublished(_)) => return Ok(SelfUpdateStatus::NoReleasePublished),
        Err(EnviumError::Http(reason)) => return Ok(SelfUpdateStatus::CheckFailed { reason }),
        Err(err) => return Err(err),
    };

    let latest_ver = normalize_tag_version(&release.tag_name)?;
    let current_ver = normalize_tag_version(current_version)?;
    if latest_ver <= current_ver {
        return Ok(SelfUpdateStatus::UpToDate {
            current: current_ver.to_string(),
        });
    }

    if check_only {
        return Ok(SelfUpdateStatus::UpdateAvailable {
            current: current_ver.to_string(),
            latest: latest_ver.to_string(),
        });
    }

    let binary_asset = release
        .assets
        .iter()
        .find(|a| a.name == RELEASE_ASSET_NAME)
        .ok_or_else(|| {
            EnviumError::Platform(format!(
                "release {} is missing asset `{RELEASE_ASSET_NAME}`",
                release.tag_name
            ))
        })?;
    let sums_asset = release
        .assets
        .iter()
        .find(|a| a.name == CHECKSUM_ASSET_NAME)
        .ok_or_else(|| {
            EnviumError::Platform(format!(
                "release {} is missing asset `{CHECKSUM_ASSET_NAME}`",
                release.tag_name
            ))
        })?;

    let sums_text = fetcher.download_text(&sums_asset.download_url)?;
    let expected_sha256 = parse_sha256sums(&sums_text, RELEASE_ASSET_NAME).ok_or_else(|| {
        EnviumError::Platform(format!(
            "`{CHECKSUM_ASSET_NAME}` does not contain an entry for `{RELEASE_ASSET_NAME}`"
        ))
    })?;

    fs::create_dir_all(&paths.bin_dir)?;
    let staged_exe = paths.bin_dir.join("envium.exe.new");
    let actual_sha256 =
        match fetcher.download_to_file_with_sha256(&binary_asset.download_url, &staged_exe) {
            Ok(hash) => hash,
            Err(err) => {
                let _ = fs::remove_file(&staged_exe);
                return Err(err);
            }
        };

    if !actual_sha256.eq_ignore_ascii_case(&expected_sha256) {
        let _ = fs::remove_file(&staged_exe);
        return Err(EnviumError::ChecksumMismatch {
            asset: RELEASE_ASSET_NAME.to_string(),
            expected: expected_sha256,
            actual: actual_sha256,
        });
    }

    swap_executable(&paths.exe_path, &staged_exe, &paths.old_exe_path)?;
    Ok(SelfUpdateStatus::Updated {
        from: current_ver.to_string(),
        to: latest_ver.to_string(),
    })
}

/// Safely swaps a running Windows executable by renaming it to `.old` before placing the new file.
pub fn swap_executable(current_exe: &Path, new_exe: &Path, old_exe: &Path) -> Result<()> {
    if old_exe.exists() {
        let _ = fs::remove_file(old_exe);
    }

    let had_current = current_exe.exists();
    if had_current {
        fs::rename(current_exe, old_exe)?;
    }

    if let Err(err) = fs::rename(new_exe, current_exe) {
        if had_current && old_exe.exists() {
            let _ = fs::rename(old_exe, current_exe);
        }
        return Err(err.into());
    }

    Ok(())
}

pub fn normalize_tag_version(raw: &str) -> Result<Version> {
    let trimmed = raw.trim().trim_start_matches('v');
    Version::parse(trimmed).map_err(|err| EnviumError::InvalidVersion {
        raw: raw.to_string(),
        reason: err.to_string(),
    })
}

pub fn parse_sha256sums(contents: &str, asset_name: &str) -> Option<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let file = parts.next()?.trim_start_matches('*');
        let file_base = Path::new(file)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(file);
        if (file == asset_name || file_base == asset_name)
            && hash.len() == 64
            && hash.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}
