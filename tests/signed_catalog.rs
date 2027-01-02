//! Offline end-to-end test for the signed community catalog client side
//! (ROADMAP Phase 4.4/4.5): pinned-key verification, recipe checksum gate,
//! local cache activation and inferred/unverified lifecycle metadata.

use std::fs;
use std::path::PathBuf;

use easyai::catalog;
use easyai::db;
use easyai::jobs::JobManager;
use easyai::lifecycle;
use easyai::signed_catalog;

fn temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "easyai-signed-catalog-{label}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture(name: &str) -> Vec<u8> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    fs::read(root.join("tests/fixtures/signed_catalog").join(name)).unwrap()
}

#[test]
fn pinned_key_verifies_and_syncs_cached_catalog_offline() {
    let index_bytes = fixture("index.json");
    let signature = String::from_utf8(fixture("index.json.sig")).unwrap();
    let recipe_bytes = fixture("recipes/demo.json");

    let index = signed_catalog::verify_index_pinned(&index_bytes, &signature).unwrap();
    assert_eq!(index.recipes.len(), 1);
    assert_eq!(index.recipes[0].id, "demo");

    let app_data = temp_dir("app-data");
    let report = signed_catalog::sync_with_fetcher(
        &app_data,
        "https://catalog.test/index.json",
        "https://catalog.test/index.json.sig",
        "https://catalog.test/",
        |url| match url {
            "https://catalog.test/index.json" => Ok(index_bytes.clone()),
            "https://catalog.test/index.json.sig" => Ok(signature.clone().into_bytes()),
            "https://catalog.test/recipes/demo.json" => Ok(recipe_bytes.clone()),
            other => Err(format!("unexpected fetch {other}")),
        },
    )
    .unwrap();
    assert_eq!(report.installed, vec!["demo".to_string()]);
    assert!(report.removed.is_empty());

    let entries = catalog::entries(&app_data).unwrap();
    assert!(entries
        .iter()
        .any(|entry| entry.recipe.id == "demo" && entry.source.is_some()));

    let db_path = app_data.join("easyai.db");
    db::init(&db_path).unwrap();
    let jobs = JobManager::new();
    let detail = lifecycle::get_app_detail(&db_path, &app_data, &jobs, "demo").unwrap();
    assert!(detail.inferred);
    assert!(detail.unverified);
    assert_eq!(
        detail.source_url.as_deref(),
        Some("https://github.com/owner/demo")
    );

    // Tampering with the index breaks the pinned-key signature check.
    let mut tampered = index_bytes.clone();
    tampered.push(b' ');
    assert!(signed_catalog::verify_index_pinned(&tampered, &signature).is_err());

    let _ = fs::remove_dir_all(&app_data);
}

#[test]
fn sync_rejects_tampered_recipe_and_keeps_previous_cache() {
    let index_bytes = fixture("index.json");
    let signature = String::from_utf8(fixture("index.json.sig")).unwrap();
    let recipe_bytes = fixture("recipes/demo.json");
    let app_data = temp_dir("tamper");

    // Seed a valid cache first.
    signed_catalog::sync_with_fetcher(&app_data, "index", "sig", "base", |url| match url {
        "index" => Ok(index_bytes.clone()),
        "sig" => Ok(signature.clone().into_bytes()),
        "base/recipes/demo.json" => Ok(recipe_bytes.clone()),
        other => Err(format!("unexpected fetch {other}")),
    })
    .unwrap();
    let cached = app_data.join("catalog/community/demo.json");
    assert!(cached.exists());

    let mut tampered_recipe = recipe_bytes.clone();
    tampered_recipe.extend_from_slice(b"\n");
    let err =
        signed_catalog::sync_with_fetcher(&app_data, "index", "sig", "base", |url| match url {
            "index" => Ok(index_bytes.clone()),
            "sig" => Ok(signature.clone().into_bytes()),
            "base/recipes/demo.json" => Ok(tampered_recipe.clone()),
            other => Err(format!("unexpected fetch {other}")),
        })
        .unwrap_err();
    assert!(err.contains("checksum mismatch"), "{err}");
    assert!(cached.exists());

    let _ = fs::remove_dir_all(&app_data);
}
