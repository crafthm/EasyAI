//! `smoke drift`: compare a live smoke summary with the previous night's
//! summary, mark regressed recipes stale in the catalog, optionally stamp
//! passing scopes, and produce an issue body.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use easyai::catalog::{RecipeVerification, StaleInfo, VerifiedScope};
use serde_json::Value;

use crate::drive::DriveResult;
use crate::run::{CellSummary, RunSummary};
use crate::stamp::{read_verification, save_recipe, today, upsert_scope, write_verification};

pub struct DriftOptions {
    pub current: PathBuf,
    pub previous: Option<PathBuf>,
    pub catalog: PathBuf,
    pub stamp: bool,
    pub issue_body: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct DriftReport {
    pub failures: Vec<CellSummary>,
    pub regressions: Vec<CellSummary>,
    pub marked_stale: Vec<String>,
    pub cleared_stale: Vec<String>,
    pub stamped: usize,
}

fn find_recipe_file(catalog: &Path, recipe_id: &str) -> Option<(PathBuf, Value)> {
    let mut stack = vec![catalog.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(doc) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if doc.get("id").and_then(Value::as_str) == Some(recipe_id) {
                return Some((path, doc));
            }
        }
    }
    None
}

fn failed_assertions(result_path: &str) -> Vec<String> {
    let Ok(text) = fs::read_to_string(result_path) else {
        return Vec::new();
    };
    let Ok(result) = serde_json::from_str::<DriveResult>(&text) else {
        return Vec::new();
    };
    result
        .assertions
        .into_iter()
        .filter(|assertion| !assertion.pass)
        .map(|assertion| {
            if assertion.detail.is_empty() {
                assertion.name
            } else {
                format!("{}: {}", assertion.name, assertion.detail)
            }
        })
        .collect()
}

fn issue_markdown(report: &DriftReport) -> String {
    let mut md = format!("## Nightly live smoke drift ({})\n\n", today());
    if !report.regressions.is_empty() {
        md.push_str("### Regressions (previously passed)\n\n");
        for cell in &report.regressions {
            md.push_str(&format!("- `{}` ({})\n", cell.cell_id, cell.recipe));
        }
        md.push('\n');
    }
    md.push_str("### Failing cells\n\n");
    md.push_str("| cell | image | injection | result |\n|---|---|---|---|\n");
    for cell in &report.failures {
        md.push_str(&format!(
            "| {} | {} | {} | `{}` |\n",
            cell.cell_id,
            cell.image,
            cell.injection.as_deref().unwrap_or("-"),
            cell.result_path
        ));
    }
    md.push_str("\n### Details\n\n");
    for cell in &report.failures {
        md.push_str(&format!("#### {}\n\n", cell.cell_id));
        if let Some(error) = &cell.error {
            md.push_str(&format!("- error: {error}\n"));
        }
        for assertion in failed_assertions(&cell.result_path) {
            md.push_str(&format!("- failed assertion: {assertion}\n"));
        }
        md.push_str(&format!("- result: `{}`\n\n", cell.result_path));
    }
    if !report.marked_stale.is_empty() {
        md.push_str(&format!(
            "\nMarked stale in catalog: {}\n",
            report.marked_stale.join(", ")
        ));
    }
    md
}

pub fn drift(opts: &DriftOptions) -> Result<DriftReport, String> {
    let current_text = fs::read_to_string(&opts.current)
        .map_err(|err| format!("cannot read {}: {err}", opts.current.display()))?;
    let current: RunSummary = serde_json::from_str(&current_text)
        .map_err(|err| format!("invalid summary {}: {err}", opts.current.display()))?;
    let previous: Option<RunSummary> = match &opts.previous {
        Some(path) => {
            let text = fs::read_to_string(path)
                .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
            Some(
                serde_json::from_str(&text)
                    .map_err(|err| format!("invalid summary {}: {err}", path.display()))?,
            )
        }
        None => None,
    };
    let previous_verdicts: BTreeMap<String, String> = previous
        .map(|summary| {
            summary
                .cells
                .into_iter()
                .map(|cell| (cell.cell_id, cell.verdict))
                .collect()
        })
        .unwrap_or_default();

    let mut report = DriftReport::default();
    let mut by_recipe: BTreeMap<String, Vec<&CellSummary>> = BTreeMap::new();
    for cell in &current.cells {
        by_recipe
            .entry(cell.recipe_id.clone())
            .or_default()
            .push(cell);
        if cell.verdict != "pass" {
            if previous_verdicts
                .get(&cell.cell_id)
                .is_some_and(|verdict| verdict == "pass")
            {
                report.regressions.push(cell.clone());
            }
            report.failures.push(cell.clone());
        }
    }

    for (recipe_id, cells) in &by_recipe {
        let Some((path, mut doc)) = find_recipe_file(&opts.catalog, recipe_id) else {
            continue;
        };
        let mut verification: RecipeVerification = read_verification(&doc);
        let mut changed = false;
        let failing: Vec<&CellSummary> = cells
            .iter()
            .copied()
            .filter(|cell| cell.verdict != "pass")
            .collect();
        if !failing.is_empty() {
            let since = verification
                .stale
                .as_ref()
                .map(|stale| stale.since.clone())
                .filter(|since| !since.is_empty())
                .unwrap_or_else(today);
            let reason = format!(
                "nightly live smoke failed: {}",
                failing
                    .iter()
                    .map(|cell| cell.cell_id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let issue_url = verification
                .stale
                .as_ref()
                .and_then(|stale| stale.issue_url.clone());
            verification.stale = Some(StaleInfo {
                since,
                reason,
                issue_url,
            });
            report.marked_stale.push(recipe_id.clone());
            changed = true;
        } else if verification.stale.is_some() {
            verification.stale = None;
            report.cleared_stale.push(recipe_id.clone());
            changed = true;
        }
        if opts.stamp {
            for cell in cells.iter().filter(|cell| cell.verdict == "pass") {
                let Ok(text) = fs::read_to_string(&cell.result_path) else {
                    continue;
                };
                let Ok(result) = serde_json::from_str::<DriveResult>(&text) else {
                    continue;
                };
                if result.injection.is_some() || result.verdict != "pass" {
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
                report.stamped += 1;
                changed = true;
            }
        }
        if changed {
            write_verification(&mut doc, &verification);
            save_recipe(&path, &doc)?;
        }
    }

    if let Some(issue_path) = &opts.issue_body {
        if report.failures.is_empty() {
            let _ = fs::remove_file(issue_path);
        } else {
            if let Some(parent) = issue_path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)
                        .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
                }
            }
            fs::write(issue_path, issue_markdown(&report))
                .map_err(|err| format!("cannot write {}: {err}", issue_path.display()))?;
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{drift, DriftOptions};
    use crate::run::{CellSummary, RunSummary};
    use crate::stamp::read_verification;

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("easyai-drift-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn cell(recipe_id: &str, verdict: &str, result_path: &str) -> CellSummary {
        CellSummary {
            cell_id: format!("{recipe_id}-default-ubuntu-24.04-live-none"),
            recipe_id: recipe_id.to_string(),
            recipe: format!("catalog/{recipe_id}.json"),
            method_id: None,
            image: "ubuntu:24.04".to_string(),
            mode: "live".to_string(),
            injection: None,
            verdict: verdict.to_string(),
            duration_ms: 1,
            result_path: result_path.to_string(),
            error: None,
        }
    }

    fn write_summary(path: &PathBuf, cells: Vec<CellSummary>) {
        let summary = RunSummary {
            mode: "live".to_string(),
            cells,
        };
        fs::write(path, serde_json::to_string_pretty(&summary).unwrap()).unwrap();
    }

    fn write_recipe(root: &Path, id: &str) -> PathBuf {
        let catalog = root.join("catalog");
        fs::create_dir_all(&catalog).unwrap();
        let path = catalog.join(format!("{id}.json"));
        let recipe = serde_json::json!({
            "id": id,
            "name": id,
            "platforms": ["linux-x86_64"],
            "methods": [{
                "id": "script",
                "kind": "script",
                "version": { "type": "github-release", "repo": "demo/demo" },
                "uninstall": { "remove_paths": ["{app_dir}"] }
            }]
        });
        fs::write(&path, serde_json::to_string_pretty(&recipe).unwrap()).unwrap();
        path
    }

    #[test]
    fn marks_regressed_recipe_stale_and_writes_issue() {
        let root = temp_root("stale");
        let recipe_path = write_recipe(&root, "demo");
        let result_path = root.join("result.json");
        fs::write(&result_path, "{}").unwrap();
        let current = root.join("current.json");
        write_summary(
            &current,
            vec![cell("demo", "fail", &result_path.to_string_lossy())],
        );
        let previous = root.join("previous.json");
        write_summary(
            &previous,
            vec![cell("demo", "pass", &result_path.to_string_lossy())],
        );
        let issue = root.join("issue.md");
        let report = drift(&DriftOptions {
            current,
            previous: Some(previous),
            catalog: root.join("catalog"),
            stamp: false,
            issue_body: Some(issue.clone()),
        })
        .unwrap();
        assert_eq!(report.regressions.len(), 1);
        assert_eq!(report.marked_stale, vec!["demo".to_string()]);
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        let verification = read_verification(&doc);
        let stale = verification.stale.expect("stale marker");
        assert!(stale.reason.contains("nightly live smoke failed"));
        let issue_text = fs::read_to_string(&issue).unwrap();
        assert!(issue_text.contains("Regressions (previously passed)"));
        assert!(issue_text.contains("demo-default-ubuntu-24.04-live-none"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clears_stale_on_pass_and_stamps_scope() {
        let root = temp_root("clear");
        let recipe_path = write_recipe(&root, "demo");
        let result_path = root.join("result.json");
        let drive_result = serde_json::json!({
            "recipe_id": "demo",
            "method_id": "script",
            "platform": "linux-x86_64",
            "method_kind": "script",
            "image": "ubuntu:24.04",
            "mode": "live",
            "injection": null,
            "phases": [],
            "assertions": [],
            "residue": [],
            "verified_scope": "linux-x86_64 / ubuntu:24.04 / script",
            "verdict": "pass"
        });
        fs::write(&result_path, serde_json::to_string(&drive_result).unwrap()).unwrap();
        let mut doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        doc["verification"] = serde_json::json!({
            "stale": { "since": "2026-12-31", "reason": "old failure" }
        });
        fs::write(&recipe_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
        let current = root.join("current.json");
        write_summary(
            &current,
            vec![cell("demo", "pass", &result_path.to_string_lossy())],
        );
        let report = drift(&DriftOptions {
            current,
            previous: None,
            catalog: root.join("catalog"),
            stamp: true,
            issue_body: None,
        })
        .unwrap();
        assert_eq!(report.cleared_stale, vec!["demo".to_string()]);
        assert_eq!(report.stamped, 1);
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        let verification = read_verification(&doc);
        assert!(verification.stale.is_none());
        assert_eq!(verification.scopes.len(), 1);
        assert_eq!(verification.scopes[0].method_kind, "script");
        let _ = fs::remove_dir_all(&root);
    }
}
