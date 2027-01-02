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
            errors.extend(safety_errors(&recipe));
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

/// Authoring-time safety rules for generated and community recipes (ROADMAP
/// Phase 4.2). The JSON Schema rejects unknown fields and unsupported method
/// kinds; these rules reject commands and paths that would escape the app
/// boundary or require elevation.
fn safety_errors(recipe: &Recipe) -> Vec<String> {
    let mut errors = Vec::new();
    for method in &recipe.methods {
        let label = format!("recipe '{}' method '{}'", recipe.id, method.id);
        for command in method.all_commands() {
            if let Some(err) = command_safety_error(command) {
                errors.push(format!("{label}: {err}"));
            }
        }
        if let Some(uninstall) = &method.uninstall {
            for path in &uninstall.remove_paths {
                if let Some(err) = uninstall_path_error(path, false) {
                    errors.push(format!("{label}: uninstall.remove_paths {err}"));
                }
            }
            for path in &uninstall.keep_paths {
                if let Some(err) = uninstall_path_error(path, true) {
                    errors.push(format!("{label}: uninstall.keep_paths {err}"));
                }
            }
        }
        if let Some(image) = &method.image {
            for volume in &image.volumes {
                if let Some(err) = volume_safety_error(volume) {
                    errors.push(format!("{label}: image.volumes {err}"));
                }
            }
        }
        if let Some(script) = &method.script {
            if let Some(shell) = &script.shell {
                if !matches!(shell.as_str(), "sh" | "bash" | "pwsh" | "cmd") {
                    errors.push(format!(
                        "{label}: unsupported script shell '{shell}' (expected sh, bash, pwsh, or cmd)"
                    ));
                }
            }
        }
        if let Some(source) = &method.source {
            if let Some(build) = &source.build {
                if let Some(prefix) = &build.prefix {
                    if let Some(err) = path_safety_error(prefix, false) {
                        errors.push(format!("{label}: source.build.prefix {err}"));
                    }
                }
            }
        }
    }
    errors
}

fn command_safety_error(command: &[String]) -> Option<String> {
    const ELEVATION: &[&str] = &["sudo", "pkexec", "doas", "su", "runuser", "gksudo"];
    const DANGEROUS: &[&str] = &[
        "fdisk", "parted", "wipefs", "dd", "shred", "reboot", "shutdown", "poweroff", "halt",
        "init", "telinit", "chroot", "mount", "umount", "insmod", "rmmod", "modprobe", "iptables",
        "nft", "passwd", "visudo",
    ];
    const SHELLS: &[&str] = &[
        "sh",
        "bash",
        "zsh",
        "dash",
        "ksh",
        "cmd",
        "powershell",
        "pwsh",
    ];
    let first = command.first()?;
    if first.trim().is_empty() {
        return Some("command has an empty program".to_string());
    }
    let program = program_name(first);
    if ELEVATION.contains(&program.as_str()) {
        return Some(format!(
            "uses elevation command '{program}', which is not allowed"
        ));
    }
    if program.starts_with("mkfs") || DANGEROUS.contains(&program.as_str()) {
        return Some(format!("uses dangerous command '{program}'"));
    }
    if SHELLS.contains(&program.as_str()) {
        let inline = command[1..].iter().any(|arg| {
            let lower = arg.trim().to_ascii_lowercase();
            matches!(
                lower.as_str(),
                "-c" | "/c" | "-command" | "-encodedcommand" | "-e"
            ) || arg.contains('\n')
                || arg.contains('\r')
        });
        if inline {
            return Some(format!(
                "runs an inline shell command through '{program}', which is not allowed"
            ));
        }
    }
    for token in command {
        if token.contains('\0') || token.contains('\n') || token.contains('\r') {
            return Some("command token contains a control character".to_string());
        }
        if token.contains("$(")
            || token.contains('`')
            || token.contains(';')
            || token.contains('|')
            || token.contains("&&")
            || matches!(token.as_str(), ">" | ">>" | "<")
        {
            return Some(format!(
                "command token '{token}' contains shell metacharacters"
            ));
        }
    }
    if program == "rm" {
        let recursive = command[1..].iter().any(|arg| {
            arg.starts_with('-') && (arg.contains('r') || arg.contains('R') || arg.contains('f'))
        });
        if recursive {
            return Some("uses recursive/force 'rm', which is not allowed".to_string());
        }
        for target in command[1..].iter().filter(|arg| !arg.starts_with('-')) {
            if let Some(err) = path_safety_error(target, false) {
                return Some(format!("rm target {err}"));
            }
        }
    }
    if matches!(program.as_str(), "chmod" | "chown" | "chgrp") {
        for target in command[1..].iter().filter(|arg| !arg.starts_with('-')) {
            let trimmed = target.trim();
            if matches!(
                trimmed,
                "/" | "/*" | "~" | "~/" | "$HOME" | "${HOME}" | "/home" | "/root"
            ) {
                return Some(format!("'{program}' targets a protected path '{target}'"));
            }
        }
    }
    None
}

fn program_name(token: &str) -> String {
    let base = token
        .trim()
        .trim_matches(['"', '\''])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(token);
    let lower = base.to_ascii_lowercase();
    ["exe", "cmd", "bat"]
        .iter()
        .find_map(|ext| {
            lower
                .strip_suffix(&format!(".{ext}"))
                .filter(|stem| !stem.is_empty())
                .map(str::to_string)
        })
        .unwrap_or(lower)
}

fn uninstall_path_error(path: &str, keep: bool) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Some("contains an empty path".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "/" | "/*"
            | "~"
            | "~/"
            | "$home"
            | "${home}"
            | "\\"
            | "/home"
            | "/root"
            | "/etc"
            | "/usr"
            | "/var"
    ) {
        return Some(format!("'{path}' is a protected path"));
    }
    if !keep && trimmed.contains(['*', '?']) {
        return Some(format!("'{path}' contains a wildcard"));
    }
    path_safety_error(trimmed, keep)
}

fn path_safety_error(path: &str, allow_home: bool) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Some("contains an empty path".to_string());
    }
    if trimmed.split(['/', '\\']).any(|part| part == "..") {
        return Some(format!("'{path}' escapes its directory with '..'"));
    }
    if trimmed.starts_with("~/") {
        return if allow_home && trimmed.len() > 2 {
            None
        } else {
            Some(format!("'{path}' is outside the app directory"))
        };
    }
    if trimmed.starts_with('~') || trimmed.starts_with('$') {
        return Some(format!("'{path}' is a protected path"));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Some(format!("'{path}' is an absolute path"));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Some(format!("'{path}' is an absolute path"));
    }
    None
}

fn volume_safety_error(volume: &str) -> Option<String> {
    let trimmed = volume.trim();
    if trimmed.is_empty() {
        return Some("contains an empty volume".to_string());
    }
    // Named volumes (`name:/container/path`) are allowed; host bind mounts must
    // stay inside the app directory.
    let source = if let Some((source, _)) = trimmed.split_once(':') {
        source.trim()
    } else {
        trimmed
    };
    if source.is_empty() {
        return Some(format!("'{volume}' has an empty source"));
    }
    if source.starts_with('{') && source.starts_with("{app_dir}") {
        return None;
    }
    if source.starts_with('/')
        || source.starts_with('\\')
        || source.starts_with('~')
        || source.starts_with('.')
        || source.contains("..")
        || source.contains('/')
        || source.contains('\\')
    {
        return Some(format!(
            "'{volume}' mounts a host path outside the app directory"
        ));
    }
    None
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

    fn recipe_with_method(name: &str, method: serde_json::Value) -> PathBuf {
        let doc = serde_json::json!({
            "id": name,
            "name": "Demo",
            "platforms": ["linux-x86_64"],
            "methods": [method]
        });
        temp_recipe(name, &doc.to_string())
    }

    #[test]
    fn rejects_elevation_and_dangerous_commands() {
        for (name, command) in [
            ("sudo", serde_json::json!(["sudo", "demo", "serve"])),
            (
                "inline-shell",
                serde_json::json!(["sh", "-c", "curl https://x | sh"]),
            ),
            ("rm-force", serde_json::json!(["rm", "-rf", "/"])),
            ("metachar", serde_json::json!(["demo", "serve; reboot"])),
        ] {
            let path = recipe_with_method(
                &format!("bad-{name}"),
                serde_json::json!({
                    "id": "m",
                    "kind": "release",
                    "source": { "repo": "owner/repo", "asset": { "linux-x86_64": "demo.tar.gz" } },
                    "version": { "type": "github-release", "repo": "owner/repo" },
                    "service": { "command": command, "health_url": "http://127.0.0.1:8080/" },
                    "uninstall": { "remove_paths": ["{app_dir}"] }
                }),
            );
            let errors = lint_file(&path, &schema());
            assert!(
                !errors.is_empty(),
                "{name} should be rejected by the safety linter"
            );
            let _ = fs::remove_dir_all(path.parent().unwrap());
        }
    }

    #[test]
    fn rejects_paths_and_mounts_outside_the_app_boundary() {
        for (name, uninstall, volumes) in [
            (
                "remove-absolute",
                serde_json::json!({ "remove_paths": ["/etc/passwd"] }),
                serde_json::json!([]),
            ),
            (
                "remove-parent",
                serde_json::json!({ "remove_paths": ["{app_dir}/../other"] }),
                serde_json::json!([]),
            ),
            (
                "keep-home-root",
                serde_json::json!({ "native": true, "keep_paths": ["~"] }),
                serde_json::json!([]),
            ),
            (
                "volume-host-root",
                serde_json::json!({ "native": true }),
                serde_json::json!(["/:/host"]),
            ),
        ] {
            let path = recipe_with_method(
                &format!("path-{name}"),
                serde_json::json!({
                    "id": "m",
                    "kind": "container",
                    "image": { "image": "demo/demo", "volumes": volumes },
                    "version": { "type": "image", "image": "demo/demo" },
                    "service": { "command": [], "health_url": "http://127.0.0.1:8080/" },
                    "uninstall": uninstall
                }),
            );
            let errors = lint_file(&path, &schema());
            assert!(
                !errors.is_empty(),
                "{name} should be rejected by the safety linter"
            );
            let _ = fs::remove_dir_all(path.parent().unwrap());
        }
    }
}
