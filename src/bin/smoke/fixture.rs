//! Fixture artifact source and fault-injection wrappers for smoke runs.
//!
//! Fixture layout (a directory):
//!   fixtures.json        index of recorded URLs -> local files
//!   <recorded files>     raw response bodies / release assets
//!
//! The engine's `ArtifactSource` seam is replaced with [`FixtureSource`] in
//! pinned mode, so no network access is needed and every URL is deterministic.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use easyai::artifact::{ArtifactSource, Fetched};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Injection;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixtureEntry {
    pub url: String,
    /// Present for recorded responses (`fetch`); absent for binary downloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
    /// File name relative to the fixture directory.
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FixtureIndex {
    #[serde(default)]
    pub entries: Vec<FixtureEntry>,
}

impl FixtureIndex {
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join("fixtures.json");
        let text = fs::read_to_string(&path)
            .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        serde_json::from_str(&text).map_err(|err| format!("invalid {}: {err}", path.display()))
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        fs::create_dir_all(dir).map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
        let path = dir.join("fixtures.json");
        let text = serde_json::to_string_pretty(self).map_err(|err| err.to_string())?;
        fs::write(&path, text).map_err(|err| format!("cannot write {}: {err}", path.display()))
    }

    pub fn upsert(&mut self, entry: FixtureEntry) {
        self.entries.retain(|existing| existing.url != entry.url);
        self.entries.push(entry);
    }
}

pub struct FixtureSource {
    dir: PathBuf,
    entries: BTreeMap<String, FixtureEntry>,
}

impl FixtureSource {
    pub fn from_dir(dir: &Path) -> Result<Self, String> {
        let index = FixtureIndex::load(dir)?;
        let entries = index
            .entries
            .into_iter()
            .map(|entry| (entry.url.clone(), entry))
            .collect();
        Ok(Self {
            dir: dir.to_path_buf(),
            entries,
        })
    }
}

impl ArtifactSource for FixtureSource {
    fn fetch(&self, url: &str, _headers: &[(&str, &str)]) -> Result<Fetched, String> {
        let entry = self
            .entries
            .get(url)
            .ok_or_else(|| format!("fixture has no entry for {url}"))?;
        let status = entry
            .status
            .ok_or_else(|| format!("fixture entry for {url} is not a recorded response"))?;
        let body = fs::read(self.dir.join(&entry.file))
            .map_err(|err| format!("cannot read fixture {}: {err}", entry.file))?;
        Ok(Fetched {
            status,
            body,
            final_url: entry.final_url.clone(),
        })
    }

    fn download(
        &self,
        url: &str,
        destination: &Path,
        progress: &mut dyn FnMut(u64, Option<u64>) -> Result<(), String>,
    ) -> Result<(), String> {
        let entry = self
            .entries
            .get(url)
            .ok_or_else(|| format!("fixture has no entry for {url}"))?;
        let bytes = fs::read(self.dir.join(&entry.file))
            .map_err(|err| format!("cannot read fixture {}: {err}", entry.file))?;
        let total = bytes.len() as u64;
        let mut file = fs::File::create(destination)
            .map_err(|err| format!("cannot create {}: {err}", destination.display()))?;
        let mut written = 0u64;
        for chunk in bytes.chunks(64 * 1024) {
            file.write_all(chunk)
                .map_err(|err| format!("cannot write {}: {err}", destination.display()))?;
            written += chunk.len() as u64;
            progress(written, Some(total))?;
        }
        Ok(())
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Wraps a source with an injected fault (`network-cut` or `cancel`).
pub struct FaultSource {
    inner: Arc<dyn ArtifactSource>,
    injection: Injection,
    cancelled: AtomicBool,
}

impl FaultSource {
    pub fn new(inner: Arc<dyn ArtifactSource>, injection: Injection) -> Self {
        Self {
            inner,
            injection,
            cancelled: AtomicBool::new(false),
        }
    }
}

impl ArtifactSource for FaultSource {
    fn fetch(&self, url: &str, headers: &[(&str, &str)]) -> Result<Fetched, String> {
        if self.injection == Injection::NetworkCut {
            return Err("network unavailable (injected: network-cut)".to_string());
        }
        self.inner.fetch(url, headers)
    }

    fn download(
        &self,
        url: &str,
        destination: &Path,
        progress: &mut dyn FnMut(u64, Option<u64>) -> Result<(), String>,
    ) -> Result<(), String> {
        match self.injection {
            Injection::NetworkCut => Err("network unavailable (injected: network-cut)".to_string()),
            Injection::Cancel => {
                let cancelled = &self.cancelled;
                let mut wrapped = |downloaded: u64, total: Option<u64>| -> Result<(), String> {
                    progress(downloaded, total)?;
                    if !cancelled.swap(true, Ordering::SeqCst) {
                        return Err("download cancelled (injected: cancel)".to_string());
                    }
                    Ok(())
                };
                self.inner.download(url, destination, &mut wrapped)
            }
            _ => self.inner.download(url, destination, progress),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use easyai::artifact::ArtifactSource;

    use super::{sha256_hex, FixtureEntry, FixtureIndex, FixtureSource};

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("easyai-fixture-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn serves_recorded_responses_and_downloads() {
        let dir = temp_dir("serve");
        fs::write(dir.join("api.json"), b"{\"tag_name\":\"v1\"}").unwrap();
        fs::write(dir.join("asset.bin"), b"hello world").unwrap();
        let mut index = FixtureIndex::default();
        index.upsert(FixtureEntry {
            url: "https://api.example/releases/latest".to_string(),
            status: Some(200),
            final_url: None,
            file: "api.json".to_string(),
            sha256: None,
        });
        index.upsert(FixtureEntry {
            url: "https://example/asset.bin".to_string(),
            status: None,
            final_url: None,
            file: "asset.bin".to_string(),
            sha256: Some(sha256_hex(b"hello world")),
        });
        index.save(&dir).unwrap();

        let source = FixtureSource::from_dir(&dir).unwrap();
        let response = source
            .fetch("https://api.example/releases/latest", &[])
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.text().unwrap(), "{\"tag_name\":\"v1\"}");
        assert!(source.fetch("https://missing.example/", &[]).is_err());

        let destination = dir.join("downloaded.bin");
        let mut progress_calls = 0;
        source
            .download(
                "https://example/asset.bin",
                &destination,
                &mut |_downloaded, _total| {
                    progress_calls += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"hello world");
        assert_eq!(progress_calls, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_missing_download_url() {
        let dir = temp_dir("missing");
        FixtureIndex::default().save(&dir).unwrap();
        let source = FixtureSource::from_dir(&dir).unwrap();
        let err = source
            .download("https://example/nope", &dir.join("x"), &mut |_, _| Ok(()))
            .unwrap_err();
        assert!(err.contains("no entry"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }
}
