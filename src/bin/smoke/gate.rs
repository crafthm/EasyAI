//! Shared authoring-time gate: schema/safety lint followed by the Phase 1
//! smoke driver for every method. A candidate recipe reaches the review output
//! only when both gates pass (ROADMAP Phase 4.3).

use std::fs;
use std::path::Path;

use easyai::catalog::Recipe;
use serde_json::Value;

use super::drive::{self, DriveOptions};
use super::lint;

pub struct GatePassed {
    pub text: String,
}

pub fn write_and_gate(
    recipe: &Recipe,
    candidate_dir: &Path,
    fixtures: Option<&Path>,
) -> Result<GatePassed, String> {
    fs::create_dir_all(candidate_dir)
        .map_err(|err| format!("cannot create {}: {err}", candidate_dir.display()))?;
    let candidate_path = candidate_dir.join(format!("{}.json", recipe.id));
    let text = serde_json::to_string_pretty(recipe).map_err(|err| err.to_string())?;
    let text = format!("{text}\n");
    fs::write(&candidate_path, &text)
        .map_err(|err| format!("cannot write {}: {err}", candidate_path.display()))?;

    let schema: Value = serde_json::from_str(lint::SCHEMA_JSON)
        .map_err(|err| format!("embedded recipe schema is invalid JSON: {err}"))?;
    let lint_errors = lint::lint_file(&candidate_path, &schema);
    if !lint_errors.is_empty() {
        return Err(format!("lint: {}", lint_errors.join("; ")));
    }

    let mut gate_errors = Vec::new();
    for method in &recipe.methods {
        let result_dir = candidate_dir.join(format!("gate-{}", method.id));
        let result = drive::drive(&DriveOptions {
            recipe_path: candidate_path.clone(),
            method_id: Some(method.id.clone()),
            result_dir,
            image: "host".to_string(),
            mode: "pinned".to_string(),
            fixtures: fixtures.map(Path::to_path_buf),
            injection: None,
        });
        if result.verdict != "pass" {
            let failures: Vec<String> = result
                .assertions
                .iter()
                .filter(|assertion| !assertion.pass)
                .map(|assertion| format!("{}: {}", assertion.name, assertion.detail))
                .collect();
            gate_errors.push(format!(
                "smoke method '{}': {}",
                method.id,
                if failures.is_empty() {
                    "verdict=fail".to_string()
                } else {
                    failures.join("; ")
                }
            ));
        }
    }
    if !gate_errors.is_empty() {
        return Err(gate_errors.join(" | "));
    }
    let _ = candidate_path;
    Ok(GatePassed { text })
}
