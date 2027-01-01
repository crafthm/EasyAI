//! Replaceable source for remote artifacts and API responses.
//!
//! The engine reaches the network only through this module. Production uses
//! [`NetworkSource`]; authoring tools (the smoke harness) install a fixture
//! source with [`set_source`] so recipes can be verified offline and network
//! failures can be injected at the seam (docs/smoke-harness.md §5.5).

use std::path::Path;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

/// Response returned by [`ArtifactSource::fetch`].
pub struct Fetched {
    pub status: u16,
    pub body: Vec<u8>,
    /// Final URL after redirects, when the source can provide it. Used by the
    /// web release-page fallback to recover the release tag.
    pub final_url: Option<String>,
}

impl Fetched {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn text(&self) -> Result<String, String> {
        String::from_utf8(self.body.clone())
            .map_err(|err| format!("Response is not valid UTF-8: {err}"))
    }

    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T, String> {
        serde_json::from_slice(&self.body).map_err(|err| err.to_string())
    }
}

/// Replaceable source of remote artifacts and API responses.
pub trait ArtifactSource: Send + Sync {
    /// Fetches a small resource (GitHub API, README, HTML page).
    fn fetch(&self, url: &str, headers: &[(&str, &str)]) -> Result<Fetched, String>;
    /// Streams a large resource to `destination`. `progress` receives
    /// `(downloaded_bytes, total_bytes)` and may return `Err` to abort.
    fn download(
        &self,
        url: &str,
        destination: &Path,
        progress: &mut dyn FnMut(u64, Option<u64>) -> Result<(), String>,
    ) -> Result<(), String>;
}

/// Default source: the real network.
pub struct NetworkSource;

impl ArtifactSource for NetworkSource {
    fn fetch(&self, url: &str, headers: &[(&str, &str)]) -> Result<Fetched, String> {
        crate::proxy::init();
        let client = reqwest::blocking::Client::builder()
            .user_agent("EasyAI/0.1")
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|err| format!("Failed to create HTTP client: {err}"))?;
        let mut request = client.get(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().map_err(|err| err.to_string())?;
        let status = response.status().as_u16();
        let final_url = Some(response.url().to_string());
        let body = response
            .bytes()
            .map_err(|err| format!("Failed to read response: {err}"))?
            .to_vec();
        Ok(Fetched {
            status,
            body,
            final_url,
        })
    }

    fn download(
        &self,
        url: &str,
        destination: &Path,
        progress: &mut dyn FnMut(u64, Option<u64>) -> Result<(), String>,
    ) -> Result<(), String> {
        use std::io::{Read, Write};

        crate::proxy::init();
        let client = reqwest::blocking::Client::builder()
            .user_agent("EasyAI/0.1")
            // A large artifact on a slow proxy connection can legitimately
            // take many minutes, so the total timeout is generous; connection
            // setup is still bounded separately.
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(1800))
            .build()
            .map_err(|err| format!("Failed to create HTTP client: {err}"))?;
        let mut response = client
            .get(url)
            .send()
            .map_err(|err| format!("Download failed: {err}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "Download failed: server returned {}.",
                response.status()
            ));
        }
        let total = response.content_length();
        let mut file = std::fs::File::create(destination)
            .map_err(|err| format!("Failed to create {}: {err}", destination.display()))?;
        let mut buffer = [0u8; 64 * 1024];
        let mut downloaded: u64 = 0;
        loop {
            let read = response
                .read(&mut buffer)
                .map_err(|err| format!("Download interrupted: {err}"))?;
            if read == 0 {
                break;
            }
            file.write_all(&buffer[..read])
                .map_err(|err| format!("Failed to write {}: {err}", destination.display()))?;
            downloaded += read as u64;
            progress(downloaded, total)?;
        }
        Ok(())
    }
}

static SOURCE: OnceLock<RwLock<Arc<dyn ArtifactSource>>> = OnceLock::new();

fn source_cell() -> &'static RwLock<Arc<dyn ArtifactSource>> {
    SOURCE.get_or_init(|| RwLock::new(Arc::new(NetworkSource)))
}

/// Installs a custom artifact source for the rest of the process.
pub fn set_source(source: Arc<dyn ArtifactSource>) {
    if let Ok(mut cell) = source_cell().write() {
        *cell = source;
    }
}

/// Restores the default network source.
pub fn reset_source() {
    set_source(Arc::new(NetworkSource));
}

pub fn current() -> Arc<dyn ArtifactSource> {
    source_cell()
        .read()
        .map(|cell| Arc::clone(&cell))
        .unwrap_or_else(|_| Arc::new(NetworkSource))
}

/// Fetches a small resource through the active source.
pub fn fetch(url: &str, headers: &[(&str, &str)]) -> Result<Fetched, String> {
    current().fetch(url, headers)
}

/// Streams a large resource through the active source.
pub fn download(
    url: &str,
    destination: &Path,
    progress: &mut dyn FnMut(u64, Option<u64>) -> Result<(), String>,
) -> Result<(), String> {
    current().download(url, destination, progress)
}
