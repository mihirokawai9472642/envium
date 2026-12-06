use std::collections::HashMap;
use std::fs;
use std::path::Path;

use envium::error::{EnviumError, Result};
use envium::paths::EnviumPaths;
use envium::self_update::{
    cleanup_old_binary, normalize_tag_version, parse_sha256sums, run_self_update, swap_executable,
    ReleaseAsset, ReleaseFetcher, ReleaseMetadata, SelfUpdateStatus, CHECKSUM_ASSET_NAME,
    RELEASE_ASSET_NAME,
};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

struct MockFetcher {
    release: Result<ReleaseMetadata>,
    texts: HashMap<String, String>,
    blobs: HashMap<String, Vec<u8>>,
}

impl ReleaseFetcher for MockFetcher {
    fn fetch_latest_release(&self, _repo: &str) -> Result<ReleaseMetadata> {
        match &self.release {
            Ok(m) => Ok(m.clone()),
            Err(EnviumError::NoReleasePublished(r)) => {
                Err(EnviumError::NoReleasePublished(r.clone()))
            }
            Err(e) => Err(EnviumError::Platform(e.to_string())),
        }
    }

    fn download_text(&self, url: &str) -> Result<String> {
        self.texts
            .get(url)
            .cloned()
            .ok_or_else(|| EnviumError::Platform(format!("missing mock text {url}")))
    }

    fn download_to_file_with_sha256(&self, url: &str, dest: &Path) -> Result<String> {
        let bytes = self
            .blobs
            .get(url)
            .ok_or_else(|| EnviumError::Platform(format!("missing mock blob {url}")))?;
        fs::write(dest, bytes)?;
        let mut h = Sha256::new();
        h.update(bytes);
        Ok(hex::encode(h.finalize()))
    }
}

#[test]
fn parses_sha256sums_and_semver() {
    let sums = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef *envium-x86_64-pc-windows-gnu.exe\n";
    assert_eq!(
        parse_sha256sums(sums, RELEASE_ASSET_NAME).as_deref(),
        Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef")
    );
    assert!(normalize_tag_version("v0.2.0").unwrap() > normalize_tag_version("0.1.0").unwrap());
}

#[test]
fn self_update_verifies_checksum_swaps_and_cleans_up() {
    let tmp = TempDir::new().unwrap();
    let paths = EnviumPaths::from_home(tmp.path());
    paths.ensure_dirs().unwrap();
    fs::write(&paths.exe_path, b"old-binary").unwrap();

    let new_bytes = b"new-binary-v0.2.0";
    let mut h = Sha256::new();
    h.update(new_bytes);
    let expected_hash = hex::encode(h.finalize());

    let fetcher = MockFetcher {
        release: Ok(ReleaseMetadata {
            tag_name: "v0.2.0".into(),
            assets: vec![
                ReleaseAsset {
                    name: RELEASE_ASSET_NAME.into(),
                    download_url: "https://example.invalid/bin".into(),
                },
                ReleaseAsset {
                    name: CHECKSUM_ASSET_NAME.into(),
                    download_url: "https://example.invalid/sums".into(),
                },
            ],
        }),
        texts: HashMap::from([(
            "https://example.invalid/sums".into(),
            format!("{expected_hash}  {RELEASE_ASSET_NAME}\n"),
        )]),
        blobs: HashMap::from([("https://example.invalid/bin".into(), new_bytes.to_vec())]),
    };

    let check = run_self_update(&paths, "0.1.0", &fetcher, true).unwrap();
    assert_eq!(
        check,
        SelfUpdateStatus::UpdateAvailable {
            current: "0.1.0".into(),
            latest: "0.2.0".into()
        }
    );
    assert_eq!(fs::read(&paths.exe_path).unwrap(), b"old-binary");

    let applied = run_self_update(&paths, "0.1.0", &fetcher, false).unwrap();
    assert_eq!(
        applied,
        SelfUpdateStatus::Updated {
            from: "0.1.0".into(),
            to: "0.2.0".into()
        }
    );
    assert_eq!(fs::read(&paths.exe_path).unwrap(), new_bytes);
    assert_eq!(fs::read(&paths.old_exe_path).unwrap(), b"old-binary");

    cleanup_old_binary(&paths.old_exe_path);
    assert!(!paths.old_exe_path.exists());
}

#[test]
fn self_update_rejects_checksum_mismatch_and_handles_404() {
    let tmp = TempDir::new().unwrap();
    let paths = EnviumPaths::from_home(tmp.path());
    paths.ensure_dirs().unwrap();
    fs::write(&paths.exe_path, b"old-binary").unwrap();

    let bad_fetcher = MockFetcher {
        release: Ok(ReleaseMetadata {
            tag_name: "v0.2.0".into(),
            assets: vec![
                ReleaseAsset {
                    name: RELEASE_ASSET_NAME.into(),
                    download_url: "https://example.invalid/bin".into(),
                },
                ReleaseAsset {
                    name: CHECKSUM_ASSET_NAME.into(),
                    download_url: "https://example.invalid/sums".into(),
                },
            ],
        }),
        texts: HashMap::from([(
            "https://example.invalid/sums".into(),
            format!("{}  {RELEASE_ASSET_NAME}\n", "0".repeat(64)),
        )]),
        blobs: HashMap::from([("https://example.invalid/bin".into(), b"corrupted".to_vec())]),
    };

    let err = run_self_update(&paths, "0.1.0", &bad_fetcher, false).unwrap_err();
    assert!(matches!(err, EnviumError::ChecksumMismatch { .. }));
    assert_eq!(fs::read(&paths.exe_path).unwrap(), b"old-binary");

    let missing_fetcher = MockFetcher {
        release: Err(EnviumError::NoReleasePublished("repo".into())),
        texts: HashMap::new(),
        blobs: HashMap::new(),
    };
    assert_eq!(
        run_self_update(&paths, "0.1.0", &missing_fetcher, false).unwrap(),
        SelfUpdateStatus::NoReleasePublished
    );

    // Direct swap_executable smoke test
    let staged = paths.bin_dir.join("staged.exe");
    fs::write(&staged, b"swapped").unwrap();
    swap_executable(&paths.exe_path, &staged, &paths.old_exe_path).unwrap();
    assert_eq!(fs::read(&paths.exe_path).unwrap(), b"swapped");

    // Partial download failure cleans up envium.exe.new.
    struct FailingDownloadFetcher;
    impl ReleaseFetcher for FailingDownloadFetcher {
        fn fetch_latest_release(&self, _repo: &str) -> Result<ReleaseMetadata> {
            Ok(ReleaseMetadata {
                tag_name: "v0.3.0".into(),
                assets: vec![
                    ReleaseAsset {
                        name: RELEASE_ASSET_NAME.into(),
                        download_url: "https://example.invalid/bin".into(),
                    },
                    ReleaseAsset {
                        name: CHECKSUM_ASSET_NAME.into(),
                        download_url: "https://example.invalid/sums".into(),
                    },
                ],
            })
        }
        fn download_text(&self, _url: &str) -> Result<String> {
            Ok(format!("{}  {RELEASE_ASSET_NAME}\n", "a".repeat(64)))
        }
        fn download_to_file_with_sha256(&self, _url: &str, dest: &Path) -> Result<String> {
            fs::write(dest, b"partial")?;
            Err(EnviumError::Platform("network reset".into()))
        }
    }
    let dl_err = run_self_update(&paths, "0.1.0", &FailingDownloadFetcher, false).unwrap_err();
    assert!(dl_err.to_string().contains("network reset"));
    assert!(!paths.bin_dir.join("envium.exe.new").exists());

    // HTTP / rate-limit errors on latest release check degrade to CheckFailed instead of aborting update.
    struct HttpErrFetcher;
    impl ReleaseFetcher for HttpErrFetcher {
        fn fetch_latest_release(&self, _repo: &str) -> Result<ReleaseMetadata> {
            Err(EnviumError::Http("HTTP 403 rate limit".into()))
        }
        fn download_text(&self, _url: &str) -> Result<String> {
            unreachable!()
        }
        fn download_to_file_with_sha256(&self, _url: &str, _dest: &Path) -> Result<String> {
            unreachable!()
        }
    }
    assert_eq!(
        run_self_update(&paths, "0.1.0", &HttpErrFetcher, false).unwrap(),
        SelfUpdateStatus::CheckFailed {
            reason: "HTTP 403 rate limit".into()
        }
    );

    // Older release tag returns UpToDate.
    let older_fetcher = MockFetcher {
        release: Ok(ReleaseMetadata {
            tag_name: "v0.1.0".into(),
            assets: vec![],
        }),
        texts: HashMap::new(),
        blobs: HashMap::new(),
    };
    assert_eq!(
        run_self_update(&paths, "0.2.0", &older_fetcher, false).unwrap(),
        SelfUpdateStatus::UpToDate {
            current: "0.2.0".into()
        }
    );

    // Newer release missing expected asset returns an error.
    let missing_asset_fetcher = MockFetcher {
        release: Ok(ReleaseMetadata {
            tag_name: "v0.3.0".into(),
            assets: vec![],
        }),
        texts: HashMap::new(),
        blobs: HashMap::new(),
    };
    let asset_err = run_self_update(&paths, "0.1.0", &missing_asset_fetcher, false).unwrap_err();
    assert!(asset_err.to_string().contains("missing asset"));
}
