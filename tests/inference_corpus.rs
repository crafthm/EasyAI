#![cfg(feature = "smoke")]

//! Offline regression gate for the import inference chain (ROADMAP Phase 2).
//! Runs `smoke infer` against the recorded corpus and asserts that every
//! expectation and the committed baseline match.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn inference_corpus_matches_expectations_and_baseline_offline() {
    let corpus = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("inference");
    let report = std::env::temp_dir().join(format!(
        "easyai-inference-report-{}.json",
        std::process::id()
    ));
    let output = Command::new(env!("CARGO_BIN_EXE_smoke"))
        .arg("infer")
        .arg("--corpus")
        .arg(&corpus)
        .arg("--report")
        .arg(&report)
        .output()
        .expect("run smoke infer");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "smoke infer failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("method selection:"), "{stdout}");
    assert!(stdout.contains("start command:"), "{stdout}");
    assert!(stdout.contains("method false positives:"), "{stdout}");
    assert!(report.exists(), "report was not written");
    let _ = fs::remove_file(report);
}
