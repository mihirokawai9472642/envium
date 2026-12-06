use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::Local;
use serde::Serialize;
use sha2::{Digest, Sha256};
use similar::TextDiff;

use crate::error::{EnviumError, Result};
use crate::manifest::{
    contains_parent_dir, normalize_slashes, validate_safe_rel_path, ExplicitFileMapping, FileOwner,
    FileTarget, LineEnding, SyncDirSpec, UserManifest,
};
use crate::paths::{EnviumPaths, WindowsDirs};
use crate::runner::CommandRunner;
use crate::wsl::{RemoteFileState, WslClient};

pub const MAX_BACKUP_GENERATIONS: usize = 10;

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
pub struct ResolvedSyncDir {
    pub src_rel: String,
    pub target: FileTarget,
    pub dest: DestLocation,
    pub owner: FileOwner,
    pub backup_rel_prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileDiff {
    pub src_rel: String,
    pub dest_display: String,
    pub action: FileChangeAction,
    pub unified_diff: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeAction {
    Create,
    Update,
    Delete,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ApplyFilesReport {
    pub unchanged: usize,
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub deleted: Vec<String>,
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

    let mut seen_dests = BTreeMap::<String, String>::new();
    for entry in &entries {
        let key = match &entry.dest {
            DestLocation::Windows(p) => format!("windows:{}", normalize_windows_cmp_key(p)),
            DestLocation::Debian(p) => {
                format!("debian:{}", normalize_slashes(p).trim_end_matches('/'))
            }
        };
        if let Some(prev_src) = seen_dests.insert(key, entry.src_rel.clone()) {
            return Err(EnviumError::InvalidManifest {
                path: repo_dir.join("envium.toml"),
                message: format!(
                    "conflicting destination for `{prev_src}` and `{}`",
                    entry.src_rel
                ),
            });
        }
    }

    Ok(entries)
}

/// Resolves declared `[[sync_dirs]]` roots whose extraneous destination files should be pruned.
pub fn resolve_sync_dirs(
    repo_dir: &Path,
    manifest: &UserManifest,
    win_dirs: &WindowsDirs,
    wsl_user: &str,
) -> Result<Vec<ResolvedSyncDir>> {
    let mut resolved = Vec::with_capacity(manifest.sync_dirs.len());
    for spec in &manifest.sync_dirs {
        resolved.push(resolve_sync_dir_entry(repo_dir, spec, win_dirs, wsl_user)?);
    }
    Ok(resolved)
}

fn resolve_sync_dir_entry(
    repo_dir: &Path,
    spec: &SyncDirSpec,
    win_dirs: &WindowsDirs,
    wsl_user: &str,
) -> Result<ResolvedSyncDir> {
    let norm_src = normalize_slashes(spec.src.trim())
        .trim_end_matches('/')
        .to_string();
    validate_safe_rel_path(&norm_src)?;
    let abs_src = repo_dir.join(&norm_src);
    if !abs_src.is_dir() {
        return Err(EnviumError::ManifestNotFound(abs_src));
    }

    if let (Some(target), Some(raw_dest)) = (spec.target, spec.dest.as_deref()) {
        if raw_dest.trim().is_empty() || contains_parent_dir(raw_dest) {
            return Err(EnviumError::UnsafePath(raw_dest.to_string()));
        }
        let (dest, default_owner) = match target {
            FileTarget::Debian => {
                let expanded = expand_debian_dest(raw_dest, wsl_user)?;
                let trimmed = expanded.trim_end_matches('/').to_string();
                let user_home = format!("/home/{wsl_user}");
                if trimmed.is_empty()
                    || trimmed == "/"
                    || trimmed == "/etc"
                    || trimmed == "/home"
                    || trimmed == user_home
                {
                    return Err(EnviumError::UnsafePath(format!(
                        "refusing bare root path for Debian [[sync_dirs]] dest: {raw_dest}"
                    )));
                }
                let default_owner = if trimmed.starts_with("/etc/") {
                    FileOwner::Root
                } else {
                    FileOwner::User
                };
                (DestLocation::Debian(trimmed), default_owner)
            }
            FileTarget::Windows => {
                let expanded = expand_windows_dest(raw_dest, win_dirs)?;
                if is_disallowed_windows_sync_root(&expanded, win_dirs) {
                    return Err(EnviumError::UnsafePath(format!(
                        "refusing bare root directory for Windows [[sync_dirs]] dest: {raw_dest}"
                    )));
                }
                (DestLocation::Windows(expanded), FileOwner::User)
            }
        };
        return Ok(ResolvedSyncDir {
            src_rel: norm_src.clone(),
            target,
            dest,
            owner: spec.owner.unwrap_or(default_owner),
            backup_rel_prefix: norm_src,
        });
    }

    if let Some(rel) = norm_src
        .strip_prefix("debian/home/")
        .filter(|r| !r.is_empty())
    {
        return Ok(ResolvedSyncDir {
            src_rel: norm_src.clone(),
            target: FileTarget::Debian,
            dest: DestLocation::Debian(format!("/home/{wsl_user}/{rel}")),
            owner: spec.owner.unwrap_or(FileOwner::User),
            backup_rel_prefix: format!("debian/home/{rel}"),
        });
    }
    if let Some(rel) = norm_src
        .strip_prefix("debian/etc/")
        .filter(|r| !r.is_empty())
    {
        return Ok(ResolvedSyncDir {
            src_rel: norm_src.clone(),
            target: FileTarget::Debian,
            dest: DestLocation::Debian(format!("/etc/{rel}")),
            owner: spec.owner.unwrap_or(FileOwner::Root),
            backup_rel_prefix: format!("debian/etc/{rel}"),
        });
    }
    if let Some(rel) = norm_src
        .strip_prefix("windows/home/")
        .filter(|r| !r.is_empty())
    {
        return Ok(ResolvedSyncDir {
            src_rel: norm_src.clone(),
            target: FileTarget::Windows,
            dest: DestLocation::Windows(join_rel_path(&win_dirs.user_profile, rel)),
            owner: FileOwner::User,
            backup_rel_prefix: format!("windows/home/{rel}"),
        });
    }
    if let Some(rel) = norm_src
        .strip_prefix("windows/appdata/")
        .filter(|r| !r.is_empty())
    {
        return Ok(ResolvedSyncDir {
            src_rel: norm_src.clone(),
            target: FileTarget::Windows,
            dest: DestLocation::Windows(join_rel_path(&win_dirs.appdata, rel)),
            owner: FileOwner::User,
            backup_rel_prefix: format!("windows/appdata/{rel}"),
        });
    }
    if let Some(rel) = norm_src
        .strip_prefix("windows/localappdata/")
        .filter(|r| !r.is_empty())
    {
        return Ok(ResolvedSyncDir {
            src_rel: norm_src.clone(),
            target: FileTarget::Windows,
            dest: DestLocation::Windows(join_rel_path(&win_dirs.local_appdata, rel)),
            owner: FileOwner::User,
            backup_rel_prefix: format!("windows/localappdata/{rel}"),
        });
    }

    Err(EnviumError::UnmappedFile(spec.src.clone()))
}

fn is_disallowed_windows_sync_root(path: &Path, win_dirs: &WindowsDirs) -> bool {
    let roots = [
        &win_dirs.user_profile,
        &win_dirs.appdata,
        &win_dirs.local_appdata,
    ];
    let norm = normalize_windows_cmp_key(path);
    if roots.iter().any(|r| normalize_windows_cmp_key(r) == norm) {
        return true;
    }
    path.parent().is_none()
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
    if is_windows_absolute(&norm) {
        return Ok(PathBuf::from(trimmed));
    }
    Err(EnviumError::UnsafePath(format!(
        "Windows dest must be absolute or start with ~/, %USERPROFILE%/, %APPDATA%/, or %LOCALAPPDATA%/: {raw}"
    )))
}

fn is_windows_absolute(norm: &str) -> bool {
    let bytes = norm.as_bytes();
    let drive_abs =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/';
    let unc_abs = norm.starts_with("//");
    drive_abs || unc_abs
}

fn normalize_windows_cmp_key(path: &Path) -> String {
    normalize_slashes(&path.to_string_lossy())
        .trim_end_matches('/')
        .to_ascii_lowercase()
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

pub fn normalize_octal_mode(mode: &str) -> String {
    let trimmed = mode.trim().trim_start_matches('0');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Deploys all resolved files to Windows and WSL with SHA-256 + mode comparison, unified backups,
/// and optional pruning inside declared `[[sync_dirs]]`.
pub fn apply_files<R: CommandRunner>(
    paths: &EnviumPaths,
    entries: &[ResolvedFileEntry],
    sync_dirs: &[ResolvedSyncDir],
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
    check_only: bool,
) -> Result<ApplyFilesReport> {
    let mut report = ApplyFilesReport::default();
    let base_ts = Local::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    let backup_root = unique_backup_dir(&paths.backups_dir, &base_ts);

    let mut user_debian_paths = Vec::new();
    let mut root_debian_paths = Vec::new();
    for entry in entries {
        if let DestLocation::Debian(remote_path) = &entry.dest {
            match entry.owner {
                FileOwner::User => user_debian_paths.push(remote_path.as_str()),
                FileOwner::Root => root_debian_paths.push(remote_path.as_str()),
            }
        }
    }
    let user_states = wsl.batch_file_state(FileOwner::User, wsl_user, &user_debian_paths)?;
    let root_states = wsl.batch_file_state(FileOwner::Root, wsl_user, &root_debian_paths)?;

    for entry in entries {
        let raw_src = fs::read(&entry.src_abs)?;
        let desired = apply_line_ending(&raw_src, entry.line_ending);
        let desired_hash = sha256_hex(&desired);
        let expected_mode = normalize_octal_mode(entry.mode.as_deref().unwrap_or("644"));
        let mut mode_only_from: Option<String> = None;

        let existing = match &entry.dest {
            DestLocation::Windows(path) => {
                let is_symlink = matches!(
                    fs::symlink_metadata(path),
                    Ok(meta) if meta.file_type().is_symlink()
                );
                let bytes = read_windows_file(path)?;
                if !is_symlink {
                    if let Some(current) = &bytes {
                        if sha256_hex(current) == desired_hash {
                            report.unchanged += 1;
                            continue;
                        }
                    }
                }
                bytes
            }
            DestLocation::Debian(remote_path) => {
                let states = match entry.owner {
                    FileOwner::User => &user_states,
                    FileOwner::Root => &root_states,
                };
                match states.get(remote_path.as_str()) {
                    Some(RemoteFileState::Regular { sha256, mode }) if sha256 == &desired_hash => {
                        if mode == &expected_mode {
                            report.unchanged += 1;
                            continue;
                        }
                        mode_only_from = Some(mode.clone());
                        Some(desired.clone())
                    }
                    Some(RemoteFileState::Missing) => None,
                    _ => wsl.read_file(entry.owner, wsl_user, remote_path)?,
                }
            }
        };

        let dest_display = match &entry.dest {
            DestLocation::Windows(p) => p.display().to_string(),
            DestLocation::Debian(p) => format!("{}:{p}", wsl.distro()),
        };

        let action = if existing.is_some() {
            FileChangeAction::Update
        } else {
            FileChangeAction::Create
        };

        let unified_diff = if let Some(old_mode) = &mode_only_from {
            format!(
                "--- {dest_display} (mode {old_mode})\n+++ {} (mode {expected_mode})\n@@ permissions changed: {old_mode} -> {expected_mode} @@\n",
                entry.src_rel
            )
        } else {
            format_diff(
                existing.as_deref().unwrap_or(&[]),
                &desired,
                &dest_display,
                &entry.src_rel,
            )
        };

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
                FileChangeAction::Delete => {}
            }
            continue;
        }

        if mode_only_from.is_none() {
            if let Some(old_bytes) = existing {
                let backup_path = join_rel_path(&backup_root, &entry.backup_rel);
                if let Some(parent) = backup_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&backup_path, old_bytes)?;
                report.backups.push(backup_path);
            }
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
            FileChangeAction::Delete => {}
        }
    }

    if !sync_dirs.is_empty() {
        prune_sync_dirs(
            entries,
            sync_dirs,
            &backup_root,
            wsl,
            wsl_user,
            check_only,
            &mut report,
        )?;
    }

    if !check_only && !report.backups.is_empty() {
        prune_old_backups(&paths.backups_dir, MAX_BACKUP_GENERATIONS)?;
    }

    Ok(report)
}

/// Writes a single backup file under a unique timestamped directory inside `backups_dir`
/// and enforces `MAX_BACKUP_GENERATIONS`.
pub fn write_backup_file(backups_dir: &Path, backup_rel: &str, bytes: &[u8]) -> Result<PathBuf> {
    let base_ts = Local::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    let backup_root = unique_backup_dir(backups_dir, &base_ts);
    let backup_path = join_rel_path(&backup_root, backup_rel);
    if let Some(parent) = backup_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&backup_path, bytes)?;
    prune_old_backups(backups_dir, MAX_BACKUP_GENERATIONS)?;
    Ok(backup_path)
}

fn unique_backup_dir(backups_dir: &Path, base_ts: &str) -> PathBuf {
    let first = backups_dir.join(base_ts);
    if !first.exists() {
        return first;
    }
    for n in 1.. {
        let candidate = backups_dir.join(format!("{base_ts}-{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!()
}

/// Keeps only the `keep` newest timestamp directories under `backups_dir`.
pub fn prune_old_backups(backups_dir: &Path, keep: usize) -> Result<usize> {
    if !backups_dir.is_dir() {
        return Ok(0);
    }
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(backups_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = entry.file_name().to_str() {
                dirs.push((name.to_string(), path));
            }
        }
    }
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    let mut removed = 0;
    for (_, path) in dirs.into_iter().skip(keep) {
        fs::remove_dir_all(&path)?;
        removed += 1;
    }
    Ok(removed)
}

fn prune_sync_dirs<R: CommandRunner>(
    entries: &[ResolvedFileEntry],
    sync_dirs: &[ResolvedSyncDir],
    backup_root: &Path,
    wsl: &WslClient<'_, R>,
    wsl_user: &str,
    check_only: bool,
    report: &mut ApplyFilesReport,
) -> Result<()> {
    let mut managed_windows = HashSet::<String>::new();
    let mut managed_debian = HashSet::<String>::new();
    for entry in entries {
        match &entry.dest {
            DestLocation::Windows(p) => {
                managed_windows.insert(normalize_windows_cmp_key(p));
            }
            DestLocation::Debian(p) => {
                managed_debian.insert(p.clone());
            }
        }
    }

    for sync_dir in sync_dirs {
        match &sync_dir.dest {
            DestLocation::Windows(root_dir) => {
                let existing_files = list_windows_files_sorted(root_dir)?;
                for file_path in existing_files {
                    if managed_windows.contains(&normalize_windows_cmp_key(&file_path)) {
                        continue;
                    }
                    let rel = file_path
                        .strip_prefix(root_dir)
                        .map_err(|_| EnviumError::UnsafePath(file_path.display().to_string()))?;
                    let rel_str = normalize_slashes(&rel.to_string_lossy());
                    let src_rel = format!("{}/{rel_str}", sync_dir.src_rel);
                    let dest_display = file_path.display().to_string();
                    let old_bytes = read_windows_file(&file_path)?.unwrap_or_default();
                    let unified_diff = format_diff(&old_bytes, &[], &dest_display, "/dev/null");

                    report.diffs.push(FileDiff {
                        src_rel: src_rel.clone(),
                        dest_display: dest_display.clone(),
                        action: FileChangeAction::Delete,
                        unified_diff,
                    });
                    report.changed_sources.insert(src_rel);
                    report.deleted.push(dest_display);

                    if !check_only {
                        let backup_rel = format!("{}/{rel_str}", sync_dir.backup_rel_prefix);
                        let backup_path = join_rel_path(backup_root, &backup_rel);
                        if let Some(parent) = backup_path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        fs::write(&backup_path, old_bytes)?;
                        report.backups.push(backup_path);
                        delete_windows_file_and_prune_empty_dirs(&file_path, root_dir)?;
                    }
                }
            }
            DestLocation::Debian(remote_root) => {
                let prefix = format!("{}/", remote_root.trim_end_matches('/'));
                let existing_files = wsl.list_files(sync_dir.owner, wsl_user, remote_root)?;
                for remote_file in existing_files {
                    if managed_debian.contains(&remote_file) {
                        continue;
                    }
                    let rel_str = remote_file
                        .strip_prefix(&prefix)
                        .unwrap_or(remote_file.as_str());
                    let src_rel = format!("{}/{rel_str}", sync_dir.src_rel);
                    let dest_display = format!("{}:{remote_file}", wsl.distro());
                    let old_bytes = wsl
                        .read_file(sync_dir.owner, wsl_user, &remote_file)?
                        .unwrap_or_default();
                    let unified_diff = format_diff(&old_bytes, &[], &dest_display, "/dev/null");

                    report.diffs.push(FileDiff {
                        src_rel: src_rel.clone(),
                        dest_display: dest_display.clone(),
                        action: FileChangeAction::Delete,
                        unified_diff,
                    });
                    report.changed_sources.insert(src_rel);
                    report.deleted.push(dest_display);

                    if !check_only {
                        let backup_rel = format!("{}/{rel_str}", sync_dir.backup_rel_prefix);
                        let backup_path = join_rel_path(backup_root, &backup_rel);
                        if let Some(parent) = backup_path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        fs::write(&backup_path, old_bytes)?;
                        report.backups.push(backup_path);
                        wsl.delete_file_and_prune_empty_dirs(
                            sync_dir.owner,
                            wsl_user,
                            &remote_file,
                            remote_root,
                        )?;
                    }
                }
            }
        }
    }

    Ok(())
}

fn list_windows_files_sorted(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let root_meta = fs::symlink_metadata(root)?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    collect_windows_files_recursive(root, &mut out)?;
    Ok(out)
}

fn collect_windows_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut items: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    items.sort_by_key(|entry| entry.file_name());
    for entry in items {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_windows_files_recursive(&path, out)?;
        } else if meta.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn delete_windows_file_and_prune_empty_dirs(file_path: &Path, stop_dir: &Path) -> Result<()> {
    clear_readonly_if_regular(file_path)?;
    fs::remove_file(file_path)?;
    let stop_key = normalize_windows_cmp_key(stop_dir);
    let mut cur = file_path.parent();
    while let Some(dir) = cur {
        if normalize_windows_cmp_key(dir) == stop_key {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
    Ok(())
}

fn clear_readonly_if_regular(path: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    let mut perms = meta.permissions();
    if !perms.readonly() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(perms.mode() | 0o200);
    }
    #[cfg(not(unix))]
    #[allow(clippy::permissions_set_readonly_false)]
    {
        perms.set_readonly(false);
    }
    fs::set_permissions(path, perms)?;
    Ok(())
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
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent() {
        if let Ok(meta) = fs::symlink_metadata(parent) {
            if meta.file_type().is_symlink() {
                return Err(EnviumError::UnsafePath(format!(
                    "refusing to write through symlinked parent directory: {}",
                    parent.display()
                )));
            }
        }
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            fs::remove_file(path)?;
        } else {
            clear_readonly_if_regular(path)?;
        }
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{file_name}.envium.{}.{seq}.tmp",
        std::process::id()
    ));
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
