//! Recipe schema lint: structural validation against
//! `schema/recipe.schema.json` plus the engine's semantic `Recipe::validate`.

use std::fs;
use std::path::{Path, PathBuf};

use easyai::catalog::Recipe;
use serde_json::Value;

pub const SCHEMA_JSON: &str = include_str!("../../../schema/recipe.schema.json");

pub struct LintReport {
    pub path: PathBuf,
    pub errors: Vec<String>,
}

pub fn lint_paths(paths: &[PathBuf]) -> Vec<LintReport> {
    let files = expand_paths(paths);
    let schema: Value = match serde_json::from_str(SCHEMA_JSON) {
        Ok(schema) => schema,
        Err(err) => {
            return vec![LintReport {
                path: PathBuf::from("<schema>"),
                errors: vec![format!("embedded recipe schema is invalid JSON: {err}")],
            }]
        }
    };
    files
        .into_iter()
        .map(|path| {
            let errors = lint_file(&path, &schema);
            LintReport { path, errors }
        })
        .collect()
}

fn expand_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            let mut children: Vec<PathBuf> = fs::read_dir(path)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|child| {
                    child.is_file()
                        && child
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                })
                .collect();
            children.sort();
            files.extend(children);
        } else {
            files.push(path.clone());
        }
    }
    files
}

pub fn lint_file(path: &Path, schema: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => return vec![format!("cannot read file: {err}")],
    };
    let json: Value = match serde_json::from_str(&text) {
        Ok(json) => json,
        Err(err) => return vec![format!("invalid JSON: {err}")],
    };

    errors.extend(super::schema::validate(schema, &json));

    match serde_json::from_value::<Recipe>(json) {
        Ok(recipe) => {
            if let Err(err) = recipe.validate() {
                errors.push(err);
            }
            if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
                if stem != recipe.id {
                    errors.push(format!(
                        "file name '{stem}.json' does not match recipe id '{}'",
                        recipe.id
                    ));
                }
            }
        }
        Err(err) => errors.push(format!("recipe does not deserialize: {err}")),
    }
    errors
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::{lint_file, lint_paths, SCHEMA_JSON};
    use serde_json::Value;

    fn schema() -> Value {
        serde_json::from_str(SCHEMA_JSON).unwrap()
    }

    fn temp_recipe(name: &str, content: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("easyai-lint-test-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.json"));
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn bundled_catalog_recipes_pass() {
        let reports = lint_paths(&[PathBuf::from("catalog")]);
        assert!(!reports.is_empty());
        for report in reports {
            assert!(
                report.errors.is_empty(),
                "{}: {:?}",
                report.path.display(),
                report.errors
            );
        }
    }

    #[test]
    fn rejects_unknown_field() {
        let path = temp_recipe(
            "unknown-field",
            r#"{
              "id": "unknown-field",
              "name": "Demo",
              "platforms": ["linux-x86_64"],
              "methodz": []
            }"#,
        );
        let errors = lint_file(&path, &schema());
        assert!(
            errors
                .iter()
                .any(|err| err.contains("unknown field 'methodz'")),
            "{errors:?}"
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn rejects_unsupported_method_kind() {
        let path = temp_recipe(
            "bad-kind",
            r#"{
              "id": "bad-kind",
              "name": "Demo",
              "platforms": ["linux-x86_64"],
              "methods": [{ "id": "m", "kind": "teleport" }]
            }"#,
        );
        let errors = lint_file(&path, &schema());
        assert!(!errors.is_empty(), "expected an error");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn applies_semantic_validation() {
        let path = temp_recipe(
            "no-uninstall",
            r#"{
              "id": "no-uninstall",
              "name": "Demo",
              "platforms": ["linux-x86_64"],
              "methods": [{
                "id": "container",
                "kind": "container",
                "image": { "image": "demo/demo" },
                "version": { "type": "image", "image": "demo/demo" },
                "service": { "command": [], "health_url": "http://127.0.0.1:8080/" }
              }]
            }"#,
        );
        let errors = lint_file(&path, &schema());
        assert!(
            errors.iter().any(|err| err.contains("uninstall")),
            "expected a semantic uninstall error, got {errors:?}"
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn rejects_file_name_mismatch() {
        let path = temp_recipe(
            "wrong-stem",
            r#"{
              "id": "different-id",
              "name": "Demo",
              "platforms": ["linux-x86_64"],
              "methods": [{
                "id": "container",
                "kind": "container",
                "image": { "image": "demo/demo" },
                "version": { "type": "image", "image": "demo/demo" },
                "service": { "command": [], "health_url": "http://127.0.0.1:8080/" },
                "uninstall": { "native": true }
              }]
            }"#,
        );
        let errors = lint_file(&path, &schema());
        assert!(
            errors
                .iter()
                .any(|err| err.contains("does not match recipe id")),
            "{errors:?}"
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
