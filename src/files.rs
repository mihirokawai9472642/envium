use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Local;
use sha2::{Digest, Sha256};
use similar::TextDiff;

use crate::error::{EnviumError, Result};
use crate::manifest::{
    normalize_slashes, validate_safe_rel_path, ExplicitFileMapping, FileOwner, FileTarget,
    LineEnding, UserManifest,
};
use crate::paths::{EnviumPaths, WindowsDirs};
use crate::runner::CommandRunner;
use crate::wsl::WslClient;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestLocation {
    Windows(PathBuf),
    Debian(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFileEntry {
    pub src_rel: String,
    pub src_abs: PathBuf,
    pub target: FileTarget,
    pub dest: DestLocation,
    pub owner: FileOwner,
    pub mode: Option<String>,
    pub line_ending: LineEnding,
    pub backup_rel: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub src_rel: String,
    pub dest_display: String,
    pub action: FileChangeAction,
    pub unified_diff: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeAction {
    Create,
    Update,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyFilesReport {
    pub unchanged: usize,
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub backups: Vec<PathBuf>,
    pub diffs: Vec<FileDiff>,
    pub changed_sources: HashSet<String>,
}

/// Resolves all managed files from `windows/` and `debian/` conventions plus `[[files]]` overrides.
pub fn resolve_entries(
    repo_dir: &Path,
    manifest: &UserManifest,
    win_dirs: &WindowsDirs,
    wsl_user: &str,
) -> Result<Vec<ResolvedFileEntry>> {
    let explicit_map: BTreeMap<String, &ExplicitFileMapping> = manifest
        .files
        .iter()
        .map(|f| (normalize_slashes(&f.src), f))
        .collect();

    let mut candidate_srcs = BTreeMap::<String, PathBuf>::new();
    for root_name in ["debian", "windows"] {
        let dir = repo_dir.join(root_name);
        if dir.is_dir() {
            collect_files_sorted(repo_dir, &dir, &mut candidate_srcs)?;
        }
    }
    for src_rel in explicit_map.keys() {
        let abs = repo_dir.join(src_rel);
        if !abs.is_file() {
            return Err(EnviumError::ManifestNotFound(abs));
        }
        candidate_srcs.insert(src_rel.clone(), abs);
    }

    let mut entries = Vec::with_capacity(candidate_srcs.len());
    for (src_rel, src_abs) in candidate_srcs {
        let norm_src = normalize_slashes(&src_rel);
        validate_safe_rel_path(&norm_src)?;

        let explicit = explicit_map.get(&norm_src).copied();
        let entry = match explicit {
            Some(exp) => resolve_explicit_entry(&norm_src, src_abs, exp, win_dirs, wsl_user)?,
            None => resolve_convention_entry(&norm_src, src_abs, win_dirs, wsl_user)?,
        };
        entries.push(entry);
    }

    Ok(entries)
}

fn collect_files_sorted(
    repo_dir: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, PathBuf>,
) -> Result<()> {
    let mut items: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    items.sort_by_key(|entry| entry.file_name());

    for entry in items {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(EnviumError::UnsafePath(format!(
                "refusing symlink in repo: {}",
                path.display()
            )));
        }
        if meta.is_dir() {
            collect_files_sorted(repo_dir, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(repo_dir)
                .map_err(|_| EnviumError::UnsafePath(path.display().to_string()))?;
            let rel_str = normalize_slashes(&rel.to_string_lossy());
            out.insert(rel_str, path);
        }
    }
    Ok(())
}

fn resolve_convention_entry(
    norm_src: &str,
    src_abs: PathBuf,
    win_dirs: &WindowsDirs,
    wsl_user: &str,
) -> Result<ResolvedFileEntry> {
    if let Some(rel) = norm_src.strip_prefix("debian/home/") {
        return Ok(ResolvedFileEntry {
            src_rel: norm_src.to_string(),
            src_abs,
            target: FileTarget::Debian,
            dest: DestLocation::Debian(format!("/home/{wsl_user}/{rel}")),
            owner: FileOwner::User,
            mode: None,
            line_ending: LineEnding::Lf,
            backup_rel: format!("debian/home/{rel}"),
        });
    }
    if let Some(rel) = norm_src.strip_prefix("debian/etc/") {
        return Ok(ResolvedFileEntry {
            src_rel: norm_src.to_string(),
            src_abs,
            target: FileTarget::Debian,
            dest: DestLocation::Debian(format!("/etc/{rel}")),
            owner: FileOwner::Root,
            mode: Some("644".to_string()),
            line_ending: LineEnding::Lf,
            backup_rel: format!("debian/etc/{rel}"),
        });
    }
    if let Some(rel) = norm_src.strip_prefix("windows/home/") {
        return Ok(ResolvedFileEntry {
            src_rel: norm_src.to_string(),
            src_abs,
            target: FileTarget::Windows,
            dest: DestLocation::Windows(join_rel_path(&win_dirs.user_profile, rel)),
            owner: FileOwner::User,
            mode: None,
            line_ending: LineEnding::Crlf,
            backup_rel: format!("windows/home/{rel}"),
        });
    }
    if let Some(rel) = norm_src.strip_prefix("windows/appdata/") {
        return Ok(ResolvedFileEntry {
            src_rel: norm_src.to_string(),
            src_abs,
            target: FileTarget::Windows,
            dest: DestLocation::Windows(join_rel_path(&win_dirs.appdata, rel)),
            owner: FileOwner::User,
            mode: None,
            line_ending: LineEnding::Crlf,
            backup_rel: format!("windows/appdata/{rel}"),
        });
    }
    if let Some(rel) = norm_src.strip_prefix("windows/localappdata/") {
        return Ok(ResolvedFileEntry {
            src_rel: norm_src.to_string(),
            src_abs,
            target: FileTarget::Windows,
            dest: DestLocation::Windows(join_rel_path(&win_dirs.local_appdata, rel)),
            owner: FileOwner::User,
            mode: None,
            line_ending: LineEnding::Crlf,
            backup_rel: format!("windows/localappdata/{rel}"),
        });
    }

    Err(EnviumError::UnmappedFile(norm_src.to_string()))
}

fn resolve_explicit_entry(
    norm_src: &str,
    src_abs: PathBuf,
    exp: &ExplicitFileMapping,
    win_dirs: &WindowsDirs,
    wsl_user: &str,
) -> Result<ResolvedFileEntry> {
    let (dest, default_owner, default_line_ending) = match exp.target {
        FileTarget::Debian => {
            let expanded = expand_debian_dest(&exp.dest, wsl_user)?;
            let default_owner = if expanded.starts_with("/etc/") {
                FileOwner::Root
            } else {
                FileOwner::User
            };
            (
                DestLocation::Debian(expanded),
                default_owner,
                LineEnding::Lf,
            )
        }
        FileTarget::Windows => {
            let expanded = expand_windows_dest(&exp.dest, win_dirs)?;
            (
                DestLocation::Windows(expanded),
                FileOwner::User,
                LineEnding::Crlf,
            )
        }
    };

    Ok(ResolvedFileEntry {
        src_rel: norm_src.to_string(),
        src_abs,
        target: exp.target,
        dest,
        owner: exp.owner.unwrap_or(default_owner),
        mode: exp.mode.clone(),
        line_ending: exp.line_ending.unwrap_or(default_line_ending),
        backup_rel: norm_src.to_string(),
    })
}

fn expand_debian_dest(raw: &str, wsl_user: &str) -> Result<String> {
    let norm = normalize_slashes(raw.trim());
    let expanded = if let Some(rest) = norm.strip_prefix("~/") {
        format!("/home/{wsl_user}/{rest}")
    } else if norm == "~" {
        format!("/home/{wsl_user}")
    } else {
        norm
    };
    if !expanded.starts_with('/') {
        return Err(EnviumError::UnsafePath(format!(
            "Debian dest must be absolute or start with ~/: {raw}"
        )));
    }
    Ok(expanded)
}

fn expand_windows_dest(raw: &str, win_dirs: &WindowsDirs) -> Result<PathBuf> {
    let trimmed = raw.trim();
    let norm = normalize_slashes(trimmed);
    if let Some(rest) = norm.strip_prefix("~/") {
        return Ok(join_rel_path(&win_dirs.user_profile, rest));
    }
    if let Some(rest) = strip_prefix_ascii_case(&norm, "%USERPROFILE%/") {
        return Ok(join_rel_path(&win_dirs.user_profile, rest));
    }
    if let Some(rest) = strip_prefix_ascii_case(&norm, "%APPDATA%/") {
        return Ok(join_rel_path(&win_dirs.appdata, rest));
    }
    if let Some(rest) = strip_prefix_ascii_case(&norm, "%LOCALAPPDATA%/") {
        return Ok(join_rel_path(&win_dirs.local_appdata, rest));
    }
    Ok(PathBuf::from(trimmed))
}

fn strip_prefix_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn join_rel_path(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for segment in rel.split('/').filter(|s| !s.is_empty()) {
        out.push(segment);
    }
    out
}

/// Converts line endings unless the payload is binary (contains NUL) or `Raw`.
pub fn apply_line_ending(bytes: &[u8], mode: LineEnding) -> Vec<u8> {
    if mode == LineEnding::Raw || bytes.contains(&0) {
        return bytes.to_vec();
    }
    match mode {
        LineEnding::Raw => bytes.to_vec(),
        LineEnding::Lf => normalize_to_lf(bytes),
        LineEnding::Crlf => {
            let lf = normalize_to_lf(bytes);
            let mut out = Vec::with_capacity(lf.len() + 32);
            for &b in &lf {
                if b == b'\n' {
                    out.push(b'\r');
                }
                out.push(b);
            }
            out
        }
    }
}

fn normalize_to_lf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            out.push(b'\n');
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Deploys all resolved files to Windows and WSL with SHA-256 comparison and unified backups.
pub fn apply_files<R: CommandRunner>(
    paths: &EnviumPaths,
    entries: &[ResolvedFileEntry],
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
    check_only: bool,
) -> Result<ApplyFilesReport> {
    let mut report = ApplyFilesReport::default();
    let timestamp = Local::now().format("%Y%m%d-%H%M%S").to_string();

    for entry in entries {
        let raw_src = fs::read(&entry.src_abs)?;
        let desired = apply_line_ending(&raw_src, entry.line_ending);
        let desired_hash = sha256_hex(&desired);

        let existing = match &entry.dest {
            DestLocation::Windows(path) => read_windows_file(path)?,
            DestLocation::Debian(remote_path) => {
                wsl.read_file(entry.owner, wsl_user, remote_path)?
            }
        };

        if let Some(current) = &existing {
            if sha256_hex(current) == desired_hash {
                report.unchanged += 1;
                continue;
            }
        }

        let dest_display = match &entry.dest {
            DestLocation::Windows(p) => p.display().to_string(),
            DestLocation::Debian(p) => format!("{}:{p}", wsl.distro()),
        };

        let action = if existing.is_some() {
            FileChangeAction::Update
        } else {
            FileChangeAction::Create
        };

        let unified_diff = format_diff(
            existing.as_deref().unwrap_or(&[]),
            &desired,
            &dest_display,
            &entry.src_rel,
        );

        report.diffs.push(FileDiff {
            src_rel: entry.src_rel.clone(),
            dest_display: dest_display.clone(),
            action,
            unified_diff,
        });
        report.changed_sources.insert(entry.src_rel.clone());

        if check_only {
            match action {
                FileChangeAction::Create => report.created.push(dest_display),
                FileChangeAction::Update => report.updated.push(dest_display),
            }
            continue;
        }

        if let Some(old_bytes) = existing {
            let backup_path = join_rel_path(&paths.backups_dir.join(&timestamp), &entry.backup_rel);
            if let Some(parent) = backup_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&backup_path, old_bytes)?;
            report.backups.push(backup_path);
        }

        match &entry.dest {
            DestLocation::Windows(path) => atomic_write_file(path, &desired)?,
            DestLocation::Debian(remote_path) => {
                wsl.write_file(
                    entry.owner,
                    wsl_user,
                    remote_path,
                    &desired,
                    entry.mode.as_deref(),
                )?;
            }
        }

        match action {
            FileChangeAction::Create => report.created.push(dest_display),
            FileChangeAction::Update => report.updated.push(dest_display),
        }
    }

    Ok(report)
}

fn read_windows_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Atomically writes `bytes` to `path` via a sibling temporary file without
/// leaving a gap where the destination file is missing.
pub fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp = path.with_file_name(format!(".{file_name}.envium.tmp"));
    fs::write(&tmp, bytes)?;

    if let Err(err) = replace_file_atomic(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

#[cfg(windows)]
fn replace_file_atomic(src: &Path, dst: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let src_wide: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_wide: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            src_wide.as_ptr(),
            dst_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file_atomic(src: &Path, dst: &Path) -> Result<()> {
    fs::rename(src, dst)?;
    Ok(())
}

fn format_diff(old: &[u8], new: &[u8], old_label: &str, new_label: &str) -> String {
    match (std::str::from_utf8(old), std::str::from_utf8(new)) {
        (Ok(old_str), Ok(new_str)) => TextDiff::from_lines(old_str, new_str)
            .unified_diff()
            .header(old_label, new_label)
            .to_string(),
        _ => format!(
            "--- {old_label}\n+++ {new_label}\n@@ binary file changed ({} bytes -> {} bytes) @@\n",
            old.len(),
            new.len()
        ),
    }
}
