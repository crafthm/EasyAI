//! Local cache for application icons.
//!
//! The webview is intentionally proxy-free (see [`crate::proxy`]), so remote
//! icon URLs cannot be loaded directly from the frontend on networks that need
//! a proxy. The backend downloads icons through its proxied HTTP client, keeps
//! them on disk and serves them as `data:` URLs so tiles work offline too.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use sha2::Digest;
#[cfg(feature = "desktop")]
use tauri::State;

#[cfg(feature = "desktop")]
use crate::AppState;

const ICON_DIR: &str = "icons";
const MAX_ICON_BYTES: u64 = 2 * 1024 * 1024;
/// Icons that failed to download are only retried after this many seconds, so
/// an unreachable network does not stall `list_apps` on every refresh.
const RETRY_SECONDS: i64 = 600;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IconData {
    pub data_url: String,
    pub source: String,
}

#[derive(Serialize, serde::Deserialize)]
struct IconMeta {
    source: String,
    content_type: String,
    fetched_at: i64,
}

fn cache_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(ICON_DIR)
}

fn key_paths(data_dir: &Path, app_id: &str) -> (PathBuf, PathBuf) {
    let dir = cache_dir(data_dir);
    // App ids come from recipes; hash anyway so a crafted id cannot escape the
    // cache directory.
    let key = format!("{:x}", sha2::Sha256::digest(app_id.as_bytes()));
    (
        dir.join(format!("{key}.img")),
        dir.join(format!("{key}.json")),
    )
}

fn read_meta(meta_path: &Path) -> Option<IconMeta> {
    let raw = fs::read_to_string(meta_path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn sniff_content_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF8") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"\x00\x00\x01\x00") {
        return Some("image/x-icon");
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
    if head.contains("<svg") {
        return Some("image/svg+xml");
    }
    None
}

fn encode_data_url(content_type: &str, bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(23 + bytes.len().div_ceil(3) * 4);
    out.push_str("data:");
    out.push_str(content_type);
    out.push_str(";base64,");
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn data_url_for(bytes: &[u8], content_type: &str) -> String {
    encode_data_url(content_type, bytes)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn download(url: &str) -> Result<Vec<u8>, String> {
    crate::proxy::init();
    let response = reqwest::blocking::Client::builder()
        .user_agent("EasyAI/0.1")
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| format!("Failed to create HTTP client: {err}"))?
        .get(url)
        .send()
        .map_err(|err| format!("Could not reach icon URL: {err}"))?;
    if !response.status().is_success() {
        return Err(format!("Icon URL returned {}.", response.status()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_ICON_BYTES)
    {
        return Err("Icon is too large.".to_string());
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_ICON_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Could not read icon: {err}"))?;
    if bytes.len() as u64 > MAX_ICON_BYTES {
        return Err("Icon is too large.".to_string());
    }
    Ok(bytes)
}

/// Returns the icon as a data URL, downloading it when the cache is missing.
pub fn load_icon(data_dir: &Path, app_id: &str, source: &str) -> Result<IconData, String> {
    let (img_path, meta_path) = key_paths(data_dir, app_id);
    if let Some(meta) = read_meta(&meta_path) {
        if meta.source == source {
            if let Ok(bytes) = fs::read(&img_path) {
                return Ok(IconData {
                    data_url: data_url_for(&bytes, &meta.content_type),
                    source: meta.source,
                });
            }
        }
    }

    let bytes = download(source)?;
    let content_type = sniff_content_type(&bytes)
        .ok_or_else(|| "Icon URL did not return an image.".to_string())?
        .to_string();
    fs::create_dir_all(cache_dir(data_dir))
        .map_err(|err| format!("Could not create icon cache: {err}"))?;
    fs::write(&img_path, &bytes).map_err(|err| format!("Could not store icon: {err}"))?;
    let meta = IconMeta {
        source: source.to_string(),
        content_type,
        fetched_at: now_secs(),
    };
    fs::write(&meta_path, serde_json::to_string(&meta).unwrap_or_default())
        .map_err(|err| format!("Could not store icon metadata: {err}"))?;
    Ok(IconData {
        data_url: data_url_for(&bytes, &meta.content_type),
        source: meta.source,
    })
}

/// Returns the icon from the cache, fetching it on a miss and remembering
/// failures for a while so a refresh loop does not block on an unreachable
/// network. `force` bypasses the failure memory (an explicit user retry).
pub fn cached_icon(
    data_dir: &Path,
    app_id: &str,
    source: &str,
    force: bool,
) -> Result<IconData, String> {
    let (img_path, meta_path) = key_paths(data_dir, app_id);
    if let Some(meta) = read_meta(&meta_path) {
        if meta.source == source {
            if meta.content_type.is_empty() {
                if !force && now_secs() - meta.fetched_at < RETRY_SECONDS {
                    return Err("Icon download failed recently.".to_string());
                }
            } else if let Ok(bytes) = fs::read(&img_path) {
                return Ok(IconData {
                    data_url: data_url_for(&bytes, &meta.content_type),
                    source: meta.source,
                });
            }
        }
    }
    match load_icon(data_dir, app_id, source) {
        Ok(icon) => Ok(icon),
        Err(err) => {
            let _ = fs::create_dir_all(cache_dir(data_dir));
            let meta = IconMeta {
                source: source.to_string(),
                content_type: String::new(),
                fetched_at: now_secs(),
            };
            let _ = fs::write(meta_path, serde_json::to_string(&meta).unwrap_or_default());
            Err(err)
        }
    }
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn load_app_icon(
    state: State<'_, AppState>,
    app_id: String,
    source_url: String,
) -> Result<IconData, String> {
    let data_dir = state.app_data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        cached_icon(&data_dir, &app_id, &source_url, true).map_err(|err| {
            log::warn!("icon: {app_id}: {err}");
            err
        })
    })
    .await
    .map_err(|err| format!("Failed to load icon: {err}"))?
}

#[cfg(test)]
mod tests {
    use super::{encode_data_url, sniff_content_type};

    #[test]
    fn base64_round_trip_like_encoding() {
        let url = encode_data_url("image/png", b"Man");
        assert_eq!(url, "data:image/png;base64,TWFu");
        assert_eq!(
            encode_data_url("image/png", b"M"),
            "data:image/png;base64,TQ=="
        );
        assert_eq!(
            encode_data_url("image/png", b"Ma"),
            "data:image/png;base64,TWE="
        );
    }

    #[test]
    fn sniffs_common_image_types() {
        assert_eq!(
            sniff_content_type(b"\x89PNG\r\n\x1a\n..."),
            Some("image/png")
        );
        assert_eq!(sniff_content_type(b"\xff\xd8\xff..."), Some("image/jpeg"));
        assert_eq!(
            sniff_content_type(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"),
            Some("image/svg+xml")
        );
        assert_eq!(sniff_content_type(b"not an image"), None);
    }
}
