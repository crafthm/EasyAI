#![cfg(feature = "smoke")]

//! Offline end-to-end test for the authoring-time LLM generation pipeline
//! (ROADMAP Phase 4.1-4.3): fixture-backed repository metadata + recorded LLM
//! response -> lint + smoke gate -> staged review candidate.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "easyai-generate-{label}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn generate_prompt_gates_and_stages_candidate_for_review() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixtures = root.join("tests/fixtures/generate");
    let work = temp_dir("passed");
    let out = work.join("review");
    let report = work.join("report.json");
    let prompt = work.join("prompt.md");
    let output = Command::new(env!("CARGO_BIN_EXE_smoke"))
        .arg("generate")
        .arg("https://github.com/owner/demo")
        .arg("--out")
        .arg(&out)
        .arg("--report")
        .arg(&report)
        .arg("--prompt")
        .arg(&prompt)
        .arg("--response")
        .arg(fixtures.join("response.json"))
        .arg("--fixtures")
        .arg(&fixtures)
        .arg("--model")
        .arg("test-model")
        .output()
        .expect("run smoke generate");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "smoke generate failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let report_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&report).unwrap()).unwrap();
    assert_eq!(report_json["status"], "passed");
    assert_eq!(report_json["review_required"], true);
    assert_eq!(report_json["candidate_id"], "demo");
    assert_eq!(report_json["model"], "test-model");
    assert!(out.join("demo.json").exists());

    let prompt_text = fs::read_to_string(&prompt).unwrap();
    assert!(prompt_text.contains("https://github.com/owner/demo"));
    assert!(prompt_text.contains("v1.2.3"));
    assert!(prompt_text.contains("demo-linux-x86_64.tar.gz"));
    assert!(prompt_text.contains("brew install demo"));
    assert!(prompt_text.contains("Cargo.toml"));
    assert!(prompt_text.contains("\"$defs\""));

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn generate_rejects_unsafe_candidate_without_polluting_review_dir() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixtures = root.join("tests/fixtures/generate");
    let work = temp_dir("rejected");
    let out = work.join("review");
    let report = work.join("report.json");
    let response = work.join("response.json");
    // Candidate passes schema shape but uses an unsafe recipe id; the gate must
    // reject it before anything is written to --out.
    let recipe = serde_json::json!({
        "id": "../escape",
        "name": "Escape",
        "platforms": ["linux-x86_64"],
        "methods": [{
            "id": "brew",
            "kind": "package-manager",
            "when": {"os": ["linux"], "arch": ["x86_64"], "manager": ["brew"]},
            "package": {"manager": "brew", "package": "demo"},
            "version": {"type": "brew", "package": "demo"},
            "uninstall": {"native": true}
        }]
    });
    fs::write(
        &response,
        serde_json::json!({"choices": [{"message": {"content": recipe.to_string()}}]}).to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_smoke"))
        .arg("generate")
        .arg("https://github.com/owner/demo")
        .arg("--out")
        .arg(&out)
        .arg("--report")
        .arg(&report)
        .arg("--response")
        .arg(&response)
        .arg("--fixtures")
        .arg(&fixtures)
        .output()
        .expect("run smoke generate");
    assert!(!output.status.success());
    let report_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&report).unwrap()).unwrap();
    assert_eq!(report_json["status"], "rejected");
    assert_eq!(report_json["review_required"], false);
    assert!(!out.join("demo.json").exists());
    assert!(!out.exists() || fs::read_dir(&out).unwrap().next().is_none());

    let _ = fs::remove_dir_all(&work);
}
