//! Signed community catalog index: Ed25519 verification with a pinned public
//! key, plus explicit, offline-cacheable sync into `<app-data>/catalog/community`.
//!
//! Runtime paths (`entries`, `find`, install/start/stop) only read local files
//! and never fetch the index. `sync_community_catalog` is an explicit action:
//! it fetches `index.json` and its detached `.sig` through the
//! [`crate::artifact`] seam, verifies the signature, checks every recipe's
//! sha256, and only then activates the verified recipes. Network or signature
//! failures leave the previously cached catalog untouched.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
#[cfg(any(test, feature = "smoke"))]
use ring::signature::KeyPair as _;
use ring::signature::{self, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::catalog::{self, Recipe, RecipeSource};

/// Pinned Ed25519 public key for the official EasyAI catalog repository.
/// Rotation requires shipping a new release; an index signed by any other key
/// is rejected even if its contents look valid.
pub const PINNED_PUBLIC_KEY_B64: &str = "vnW+0IB0Rmdmv0pbF2a6zmPINqPWZYjtWw/YBiYzdq4=";

pub const DEFAULT_INDEX_URL: &str =
    "https://raw.githubusercontent.com/easyai-catalog/catalog/main/index.json";
pub const DEFAULT_SIGNATURE_URL: &str =
    "https://raw.githubusercontent.com/easyai-catalog/catalog/main/index.json.sig";
pub const DEFAULT_RECIPE_BASE_URL: &str =
    "https://raw.githubusercontent.com/easyai-catalog/catalog/main/";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CatalogIndex {
    pub version: u32,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub recipes: Vec<CatalogIndexEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CatalogIndexEntry {
    pub id: String,
    pub path: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_scopes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReport {
    pub index_sha256: String,
    pub installed: Vec<String>,
    pub removed: Vec<String>,
}

/// Verifies `index_bytes` against a detached base64 Ed25519 signature using
/// the pinned public key, then validates the index structure.
pub fn verify_index_pinned(
    index_bytes: &[u8],
    signature_text: &str,
) -> Result<CatalogIndex, String> {
    let public_key = STANDARD
        .decode(PINNED_PUBLIC_KEY_B64)
        .map_err(|err| format!("Pinned catalog public key is invalid: {err}"))?;
    verify_index_with_key(index_bytes, signature_text, &public_key)
}

/// Same as [`verify_index_pinned`] with an explicit public key. Used by tests
/// and key-rotation tooling.
pub fn verify_index_with_key(
    index_bytes: &[u8],
    signature_text: &str,
    public_key: &[u8],
) -> Result<CatalogIndex, String> {
    let signature = decode_signature(signature_text)?;
    let verifier = UnparsedPublicKey::new(&signature::ED25519, public_key);
    verifier
        .verify(index_bytes, &signature)
        .map_err(|_| "Catalog index signature verification failed.".to_string())?;
    let index: CatalogIndex = serde_json::from_slice(index_bytes)
        .map_err(|err| format!("Catalog index is not valid JSON: {err}"))?;
    validate_index(&index)?;
    Ok(index)
}

/// Signs raw index bytes with an Ed25519 seed (base64, 32 bytes). Authoring
/// tooling only: the runtime verifies signatures and never signs.
#[cfg(any(test, feature = "smoke"))]
pub fn sign_index_bytes(index_bytes: &[u8], seed_b64: &str) -> Result<String, String> {
    let seed = STANDARD
        .decode(seed_b64.trim())
        .map_err(|err| format!("Invalid catalog signing key: {err}"))?;
    let key_pair = signature::Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|_| "Catalog signing key must be a 32-byte Ed25519 seed.".to_string())?;
    Ok(STANDARD.encode(key_pair.sign(index_bytes).as_ref()))
}

/// Returns the base64 public key matching an Ed25519 seed. Authoring tooling
/// uses this to print/rotate the pinned key.
#[cfg(any(test, feature = "smoke"))]
pub fn public_key_b64_from_seed(seed_b64: &str) -> Result<String, String> {
    let seed = STANDARD
        .decode(seed_b64.trim())
        .map_err(|err| format!("Invalid catalog signing key: {err}"))?;
    let key_pair = signature::Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|_| "Catalog signing key must be a 32-byte Ed25519 seed.".to_string())?;
    Ok(STANDARD.encode(key_pair.public_key().as_ref()))
}

fn decode_signature(text: &str) -> Result<Vec<u8>, String> {
    let trimmed = text.trim();
    let encoded = if trimmed.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|err| format!("Catalog signature is not valid JSON: {err}"))?;
        value
            .get("signature")
            .or_else(|| value.get("sig"))
            .and_then(|value| value.as_str())
            .ok_or_else(|| "Catalog signature JSON has no signature field.".to_string())?
            .to_string()
    } else if let Some(rest) = trimmed.strip_prefix("ed25519:") {
        rest.trim().to_string()
    } else {
        trimmed
            .lines()
            .find(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|err| format!("Catalog signature is not valid base64: {err}"))?;
    if bytes.len() != 64 {
        return Err("Catalog signature must be 64 bytes.".to_string());
    }
    Ok(bytes)
}

pub fn validate_index(index: &CatalogIndex) -> Result<(), String> {
    if index.version != 1 {
        return Err(format!(
            "Unsupported catalog index version {} (expected 1).",
            index.version
        ));
    }
    let mut ids = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for entry in &index.recipes {
        if !safe_id(&entry.id) {
            return Err(format!(
                "Catalog index contains an invalid recipe id '{}'.",
                entry.id
            ));
        }
        if !ids.insert(entry.id.as_str()) {
            return Err(format!(
                "Catalog index lists recipe '{}' more than once.",
                entry.id
            ));
        }
        if !safe_recipe_path(&entry.path) {
            return Err(format!(
                "Catalog index recipe '{}' has an unsafe path '{}'.",
                entry.id, entry.path
            ));
        }
        if !paths.insert(entry.path.as_str()) {
            return Err(format!(
                "Catalog index lists path '{}' more than once.",
                entry.path
            ));
        }
        if !is_sha256(&entry.sha256) {
            return Err(format!(
                "Catalog index recipe '{}' has an invalid sha256.",
                entry.id
            ));
        }
    }
    Ok(())
}

fn safe_id(id: &str) -> bool {
    !id.trim().is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

fn safe_recipe_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') || !path.ends_with(".json") {
        return false;
    }
    let path = Path::new(path);
    if path.is_absolute() {
        return false;
    }
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Fetches and verifies the community catalog through the active artifact
/// source, then activates only the recipes covered by the verified index.
pub fn sync_community_catalog(
    app_data: &Path,
    index_url: &str,
    signature_url: &str,
    recipe_base_url: &str,
) -> Result<SyncReport, String> {
    sync_with_fetcher(app_data, index_url, signature_url, recipe_base_url, |url| {
        let fetched = crate::artifact::fetch(url, &[])?;
        if !fetched.is_success() {
            return Err(format!(
                "Fetching {url} failed with HTTP status {}.",
                fetched.status
            ));
        }
        Ok(fetched.body)
    })
}

/// Testable sync core with an injected fetcher.
pub fn sync_with_fetcher<F>(
    app_data: &Path,
    index_url: &str,
    signature_url: &str,
    recipe_base_url: &str,
    fetch: F,
) -> Result<SyncReport, String>
where
    F: Fn(&str) -> Result<Vec<u8>, String>,
{
    let public_key = STANDARD
        .decode(PINNED_PUBLIC_KEY_B64)
        .map_err(|err| format!("Pinned catalog public key is invalid: {err}"))?;
    sync_with_fetcher_and_key(
        app_data,
        index_url,
        signature_url,
        recipe_base_url,
        &public_key,
        fetch,
    )
}

fn sync_with_fetcher_and_key<F>(
    app_data: &Path,
    index_url: &str,
    signature_url: &str,
    recipe_base_url: &str,
    public_key: &[u8],
    fetch: F,
) -> Result<SyncReport, String>
where
    F: Fn(&str) -> Result<Vec<u8>, String>,
{
    let index_bytes = fetch(index_url)?;
    let signature_bytes = fetch(signature_url)?;
    let signature_text = String::from_utf8(signature_bytes)
        .map_err(|err| format!("Catalog signature is not valid UTF-8: {err}"))?;
    let index = verify_index_with_key(&index_bytes, &signature_text, public_key)?;
    let base = recipe_base_url.trim_end_matches('/');

    let mut verified = Vec::with_capacity(index.recipes.len());
    for entry in &index.recipes {
        let url = format!("{base}/{}", entry.path);
        let bytes = fetch(&url)?;
        let digest = sha256_hex(&bytes);
        if !digest.eq_ignore_ascii_case(&entry.sha256) {
            return Err(format!(
                "Recipe '{}' checksum mismatch (expected {}, got {}).",
                entry.id, entry.sha256, digest
            ));
        }
        let recipe: Recipe = serde_json::from_slice(&bytes)
            .map_err(|err| format!("Recipe '{}' is not valid JSON: {err}", entry.id))?;
        if recipe.id != entry.id {
            return Err(format!(
                "Recipe file for '{}' declares id '{}'.",
                entry.id, recipe.id
            ));
        }
        recipe
            .validate()
            .map_err(|err| format!("Recipe '{}' is invalid: {err}", entry.id))?;
        verified.push((entry.clone(), recipe));
    }

    let directory = catalog::community_dir(app_data);
    fs::create_dir_all(&directory)
        .map_err(|err| format!("Failed to create {}: {err}", directory.display()))?;
    let mut installed = Vec::new();
    let mut keep = BTreeSet::new();
    for (entry, recipe) in &verified {
        let source = RecipeSource {
            url: entry
                .source_url
                .clone()
                .unwrap_or_else(|| format!("{base}/{}", entry.path)),
            sha256: entry.sha256.to_ascii_lowercase(),
            imported_at: catalog::imported_at(),
        };
        catalog::store_community_recipe(app_data, recipe, &source)?;
        keep.insert(recipe.id.clone());
        installed.push(recipe.id.clone());
    }

    let mut removed = Vec::new();
    if let Ok(items) = fs::read_dir(&directory) {
        for item in items.flatten() {
            let path = item.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if keep.contains(stem) {
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                removed.push(stem.to_string());
            }
        }
    }
    removed.sort();

    Ok(SyncReport {
        index_sha256: sha256_hex(&index_bytes),
        installed,
        removed,
    })
}

/// Builds an index for a directory of recipe JSON files. The returned bytes are
/// deterministic (recipes sorted by id, pretty JSON with a trailing newline) so
/// the same recipe set always signs to the same bytes.
#[cfg(any(test, feature = "smoke"))]
pub fn build_index_bytes(recipes_dir: &Path, generated_at: &str) -> Result<Vec<u8>, String> {
    let mut files = Vec::new();
    for item in fs::read_dir(recipes_dir)
        .map_err(|err| format!("Failed to read {}: {err}", recipes_dir.display()))?
    {
        let path = item
            .map_err(|err| format!("Failed to read recipe directory entry: {err}"))?
            .path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        files.push(path);
    }
    files.sort();
    let mut recipes = Vec::new();
    for path in files {
        let bytes =
            fs::read(&path).map_err(|err| format!("Failed to read {}: {err}", path.display()))?;
        let recipe: Recipe = serde_json::from_slice(&bytes)
            .map_err(|err| format!("{} is not a valid recipe: {err}", path.display()))?;
        recipe
            .validate()
            .map_err(|err| format!("{} is invalid: {err}", path.display()))?;
        if !safe_id(&recipe.id) {
            return Err(format!("{} has an unsupported recipe id.", path.display()));
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("Invalid recipe file name: {}", path.display()))?;
        if file_name != format!("{}.json", recipe.id) {
            return Err(format!(
                "Recipe file {} must be named {}.json.",
                file_name, recipe.id
            ));
        }
        let scopes = recipe
            .verification
            .as_ref()
            .map(|verification| {
                verification
                    .scopes
                    .iter()
                    .map(catalog::VerifiedScope::label)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        recipes.push(CatalogIndexEntry {
            id: recipe.id.clone(),
            path: format!("recipes/{file_name}"),
            sha256: sha256_hex(&bytes),
            source_url: None,
            verified_scopes: scopes,
        });
    }
    recipes.sort_by(|left, right| left.id.cmp(&right.id));
    let index = CatalogIndex {
        version: 1,
        generated_at: generated_at.to_string(),
        recipes,
    };
    validate_index(&index)?;
    let mut bytes = serde_json::to_vec_pretty(&index)
        .map_err(|err| format!("Failed to serialize catalog index: {err}"))?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Writes a detached signature file next to the index.
#[cfg(any(test, feature = "smoke"))]
pub fn write_signature(index_bytes: &[u8], seed_b64: &str, out: &Path) -> Result<String, String> {
    let signature = sign_index_bytes(index_bytes, seed_b64)?;
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("Failed to create {}: {err}", parent.display()))?;
        }
    }
    fs::write(out, format!("{signature}\n"))
        .map_err(|err| format!("Failed to write {}: {err}", out.display()))?;
    Ok(signature)
}

/// Returns a path under the community catalog directory for a recipe id.
pub fn community_recipe_path(app_data: &Path, id: &str) -> PathBuf {
    catalog::community_dir(app_data).join(format!("{id}.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_seed() -> String {
        STANDARD.encode([7u8; 32])
    }

    fn test_public_key() -> Vec<u8> {
        STANDARD
            .decode(public_key_b64_from_seed(&test_seed()).unwrap())
            .unwrap()
    }

    fn recipe(id: &str) -> Recipe {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": "Demo",
            "platforms": ["linux-x86_64"],
            "methods": [{
                "id": "brew",
                "kind": "package-manager",
                "when": { "os": ["linux"], "arch": ["x86_64"], "manager": ["brew"] },
                "package": { "manager": "brew", "package": id },
                "version": { "type": "brew", "package": id },
                "uninstall": { "native": true }
            }]
        }))
        .unwrap()
    }

    #[test]
    fn signed_index_round_trip_and_tamper_rejection() {
        let index = CatalogIndex {
            version: 1,
            generated_at: "2027-01-01T00:00:00Z".to_string(),
            recipes: vec![CatalogIndexEntry {
                id: "demo".to_string(),
                path: "recipes/demo.json".to_string(),
                sha256: "a".repeat(64),
                source_url: Some("https://github.com/owner/demo".to_string()),
                verified_scopes: vec!["linux-x86_64 / ubuntu:24.04 / package-manager".to_string()],
            }],
        };
        let bytes = serde_json::to_vec(&index).unwrap();
        let signature = sign_index_bytes(&bytes, &test_seed()).unwrap();
        let parsed = verify_index_with_key(&bytes, &signature, &test_public_key()).unwrap();
        assert_eq!(parsed.recipes[0].id, "demo");

        let mut tampered = bytes.clone();
        tampered.push(b' ');
        assert!(
            verify_index_with_key(&tampered, &signature, &test_public_key())
                .unwrap_err()
                .contains("signature")
        );
    }

    #[test]
    fn rejects_unsafe_index_paths_and_ids() {
        let mut index = CatalogIndex {
            version: 1,
            generated_at: String::new(),
            recipes: vec![CatalogIndexEntry {
                id: "demo".to_string(),
                path: "../demo.json".to_string(),
                sha256: "b".repeat(64),
                source_url: None,
                verified_scopes: Vec::new(),
            }],
        };
        assert!(validate_index(&index).is_err());
        index.recipes[0].path = "recipes/demo.json".to_string();
        index.recipes[0].id = "../demo".to_string();
        assert!(validate_index(&index).is_err());
        index.recipes[0].id = "demo".to_string();
        index.recipes.push(index.recipes[0].clone());
        assert!(validate_index(&index).is_err());
    }

    #[test]
    fn sync_verifies_checksums_installs_and_removes_stale_recipes() {
        let directory =
            std::env::temp_dir().join(format!("easyai-signed-sync-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let recipe_bytes = serde_json::to_vec_pretty(&recipe("demo")).unwrap();
        let digest = sha256_hex(&recipe_bytes);
        let index = CatalogIndex {
            version: 1,
            generated_at: "2027-01-01T00:00:00Z".to_string(),
            recipes: vec![CatalogIndexEntry {
                id: "demo".to_string(),
                path: "recipes/demo.json".to_string(),
                sha256: digest.clone(),
                source_url: Some("https://github.com/owner/demo".to_string()),
                verified_scopes: Vec::new(),
            }],
        };
        let index_bytes = serde_json::to_vec(&index).unwrap();
        let signature = sign_index_bytes(&index_bytes, &test_seed()).unwrap();
        let stale = RecipeSource {
            url: "https://example.test/stale".to_string(),
            sha256: "c".repeat(64),
            imported_at: catalog::imported_at(),
        };
        catalog::store_community_recipe(&directory, &recipe("stale"), &stale).unwrap();
        let report = sync_with_fetcher_and_key(
            &directory,
            "https://example.test/index.json",
            "https://example.test/index.json.sig",
            "https://example.test/",
            &test_public_key(),
            |url| match url {
                "https://example.test/index.json" => Ok(index_bytes.clone()),
                "https://example.test/index.json.sig" => Ok(signature.clone().into_bytes()),
                "https://example.test/recipes/demo.json" => Ok(recipe_bytes.clone()),
                other => Err(format!("unexpected fetch {other}")),
            },
        )
        .unwrap();
        assert_eq!(report.installed, vec!["demo".to_string()]);
        assert_eq!(report.removed, vec!["stale".to_string()]);
        let entries = catalog::entries(&directory).unwrap();
        assert!(entries
            .iter()
            .any(|entry| entry.recipe.id == "demo" && entry.source.is_some()));
        assert!(!entries.iter().any(|entry| entry.recipe.id == "stale"));

        // A checksum mismatch is rejected and leaves the verified cache alone.
        let mut bad = index.clone();
        bad.recipes[0].sha256 = "d".repeat(64);
        let bad_bytes = serde_json::to_vec(&bad).unwrap();
        let bad_sig = sign_index_bytes(&bad_bytes, &test_seed()).unwrap();
        let err = sync_with_fetcher_and_key(
            &directory,
            "index",
            "sig",
            "base",
            &test_public_key(),
            |url| match url {
                "index" => Ok(bad_bytes.clone()),
                "sig" => Ok(bad_sig.clone().into_bytes()),
                _ => Ok(recipe_bytes.clone()),
            },
        )
        .unwrap_err();
        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(community_recipe_path(&directory, "demo").exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn sync_rejects_wrong_pinned_key_and_bad_checksum() {
        let directory =
            std::env::temp_dir().join(format!("easyai-signed-sync-reject-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let recipe_bytes = serde_json::to_vec_pretty(&recipe("demo")).unwrap();
        let digest = sha256_hex(&recipe_bytes);
        let index = CatalogIndex {
            version: 1,
            generated_at: String::new(),
            recipes: vec![CatalogIndexEntry {
                id: "demo".to_string(),
                path: "recipes/demo.json".to_string(),
                sha256: digest,
                source_url: None,
                verified_scopes: Vec::new(),
            }],
        };
        let index_bytes = serde_json::to_vec(&index).unwrap();
        let signature = sign_index_bytes(&index_bytes, &test_seed()).unwrap();
        // Signed with the test key, not the pinned production key.
        let err = sync_with_fetcher(&directory, "index", "sig", "base", |url| match url {
            "index" => Ok(index_bytes.clone()),
            "sig" => Ok(signature.clone().into_bytes()),
            _ => Ok(recipe_bytes.clone()),
        })
        .unwrap_err();
        assert!(err.contains("signature verification failed"), "{err}");
        assert!(!catalog::community_dir(&directory)
            .join("demo.json")
            .exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn builds_sorted_signed_index() {
        let directory =
            std::env::temp_dir().join(format!("easyai-signed-index-test-{}", std::process::id()));
        let recipes_dir = directory.join("recipes");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&recipes_dir).unwrap();
        fs::write(
            recipes_dir.join("demo.json"),
            serde_json::to_vec_pretty(&recipe("demo")).unwrap(),
        )
        .unwrap();
        let bytes = build_index_bytes(&recipes_dir, "2027-01-01T00:00:00Z").unwrap();
        let index: CatalogIndex = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(index.recipes[0].path, "recipes/demo.json");
        assert_eq!(index.recipes[0].sha256.len(), 64);
        let _ = fs::remove_dir_all(&directory);
    }
}
