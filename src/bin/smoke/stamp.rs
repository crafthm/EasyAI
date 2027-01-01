//! `smoke stamp`: write passing smoke results into a catalog recipe's
//! `verification` metadata (the data behind the UI verification badge).

use std::fs;
use std::path::{Path, PathBuf};

use easyai::catalog::{RecipeVerification, VerifiedScope};
use serde_json::Value;

use crate::drive::DriveResult;

pub fn today() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}",
        now.year(),
        now.month() as u8,
        now.day()
    )
}

pub fn read_verification(doc: &Value) -> RecipeVerification {
    doc.get("verification")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

pub fn write_verification(doc: &mut Value, verification: &RecipeVerification) {
    if let Some(object) = doc.as_object_mut() {
        if verification.scopes.is_empty() && verification.stale.is_none() {
            object.remove("verification");
        } else if let Ok(value) = serde_json::to_value(verification) {
            object.insert("verification".to_string(), value);
        }
    }
}

pub fn save_recipe(path: &Path, doc: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(doc).map_err(|err| err.to_string())?;
    fs::write(path, format!("{text}\n"))
        .map_err(|err| format!("cannot write {}: {err}", path.display()))
}

pub fn upsert_scope(verification: &mut RecipeVerification, scope: VerifiedScope) {
    verification.scopes.retain(|existing| {
        !(existing.platform == scope.platform
            && existing.image == scope.image
            && existing.method_id == scope.method_id)
    });
    verification.scopes.push(scope);
    verification
        .scopes
        .sort_by_cached_key(|scope| scope.label());
}

/// Applies passing `result.json` files to `recipe_path`. Non-passing results
/// and injected runs are ignored. Returns the number of scopes applied.
pub fn stamp(recipe_path: &Path, result_paths: &[PathBuf]) -> Result<usize, String> {
    let text = fs::read_to_string(recipe_path)
        .map_err(|err| format!("cannot read {}: {err}", recipe_path.display()))?;
    let mut doc: Value = serde_json::from_str(&text)
        .map_err(|err| format!("invalid recipe {}: {err}", recipe_path.display()))?;
    let recipe_id = doc
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{} has no id", recipe_path.display()))?
        .to_string();
    let mut verification = read_verification(&doc);
    let mut applied = 0;
    for result_path in result_paths {
        let text = fs::read_to_string(result_path)
            .map_err(|err| format!("cannot read {}: {err}", result_path.display()))?;
        let result: DriveResult = serde_json::from_str(&text)
            .map_err(|err| format!("invalid result {}: {err}", result_path.display()))?;
        if result.recipe_id != recipe_id || result.verdict != "pass" || result.injection.is_some() {
            continue;
        }
        upsert_scope(
            &mut verification,
            VerifiedScope {
                platform: result.platform,
                image: result.image,
                method_id: result.method_id,
                method_kind: result.method_kind,
                mode: result.mode,
                verified_at: today(),
            },
        );
        applied += 1;
    }
    write_verification(&mut doc, &verification);
    save_recipe(recipe_path, &doc)?;
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use easyai::catalog::Recipe;

    use super::{read_verification, stamp};
    use crate::drive::DriveResult;

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("easyai-stamp-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn result(verdict: &str, injection: Option<&str>) -> DriveResult {
        DriveResult {
            recipe_id: "demo".to_string(),
            method_id: "release-linux".to_string(),
            platform: "linux-x86_64".to_string(),
            method_kind: "release".to_string(),
            image: "ubuntu:24.04".to_string(),
            mode: "pinned".to_string(),
            injection: injection.map(str::to_string),
            phases: Vec::new(),
            assertions: Vec::new(),
            residue: Vec::new(),
            verified_scope: "linux-x86_64 / ubuntu:24.04 / release".to_string(),
            verdict: verdict.to_string(),
        }
    }

    #[test]
    fn stamps_passing_results_only() {
        let root = temp_root("pass");
        let recipe_path = root.join("demo.json");
        let recipe = serde_json::json!({
            "id": "demo",
            "name": "Demo",
            "platforms": ["linux-x86_64"],
            "methods": [{
                "id": "release-linux",
                "kind": "release",
                "source": {
                    "repo": "demo/demo",
                    "asset": { "linux-x86_64": "demo-linux-x86_64.tar.gz" }
                },
                "version": { "type": "github-release", "repo": "demo/demo" },
                "uninstall": { "remove_paths": ["{app_dir}"] }
            }]
        });
        fs::write(&recipe_path, serde_json::to_string_pretty(&recipe).unwrap()).unwrap();
        let pass_path = root.join("pass.json");
        fs::write(
            &pass_path,
            serde_json::to_string(&result("pass", None)).unwrap(),
        )
        .unwrap();
        let fail_path = root.join("fail.json");
        fs::write(
            &fail_path,
            serde_json::to_string(&result("fail", None)).unwrap(),
        )
        .unwrap();
        let injected_path = root.join("injected.json");
        fs::write(
            &injected_path,
            serde_json::to_string(&result("pass", Some("network-cut"))).unwrap(),
        )
        .unwrap();

        let applied = stamp(&recipe_path, &[pass_path, fail_path, injected_path]).unwrap();
        assert_eq!(applied, 1);
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        let verification = read_verification(&doc);
        assert_eq!(verification.scopes.len(), 1);
        assert_eq!(verification.scopes[0].method_id, "release-linux");
        assert_eq!(verification.scopes[0].mode, "pinned");
        assert!(verification.stale.is_none());
        let recipe: Recipe = serde_json::from_value(doc).unwrap();
        recipe.validate().unwrap();
        assert_eq!(
            recipe.verification_scopes(),
            vec!["linux-x86_64 / ubuntu:24.04 / release".to_string()]
        );
        let _ = fs::remove_dir_all(&root);
    }
}
