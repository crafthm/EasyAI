#![cfg(feature = "smoke")]

//! Integration tests for concurrent `smoke run` invocations.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "easyai-smoke-concurrency-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Writes a pinned fixture with a slow install script (2s) and a matching
/// script-method recipe. The delay keeps the first run's lock held long enough
/// for a second run to contend for it.
fn write_recipe(root: &Path) -> (PathBuf, PathBuf) {
    let fixtures = root.join("fixtures");
    fs::create_dir_all(&fixtures).unwrap();
    let script = b"#!/bin/sh\nsleep 2\n";
    fs::write(fixtures.join("slow.sh"), script).unwrap();
    let url = "https://fixture.invalid/slow.sh";
    let index = serde_json::json!({
        "entries": [{
            "url": url,
            "file": "slow.sh",
            "sha256": sha256_hex(script)
        }]
    });
    fs::write(
        fixtures.join("fixtures.json"),
        serde_json::to_string_pretty(&index).unwrap(),
    )
    .unwrap();

    let recipe = serde_json::json!({
        "id": "slow-demo",
        "name": "Slow demo",
        "platforms": ["linux-x86_64"],
        "methods": [{
            "id": "script",
            "kind": "script",
            "script": {
                "url": url,
                "shell": "sh",
                "probe": ["sh", "-c", "echo 1.0.0"]
            },
            "version": { "type": "github-release", "repo": "demo/slow-demo" },
            "uninstall": { "remove_paths": ["{app_dir}"] }
        }]
    });
    let recipe_path = root.join("slow-demo.json");
    fs::write(&recipe_path, serde_json::to_string_pretty(&recipe).unwrap()).unwrap();
    (recipe_path, fixtures)
}

fn spawn_run(recipe: &Path, fixtures: &Path, result_root: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_smoke"))
        .args([
            "run",
            recipe.to_str().unwrap(),
            "--image",
            "host",
            "--mode",
            "pinned",
            "--fixtures",
            fixtures.to_str().unwrap(),
            "--result-root",
            result_root.to_str().unwrap(),
            "--timeout",
            "30",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn smoke run")
}

fn output_text(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn concurrent_runs_on_same_result_root_conflict_and_release_lock() {
    let root = temp_root("same-root");
    let (recipe, fixtures) = write_recipe(&root);
    let result_root = root.join("results");

    let first = spawn_run(&recipe, &fixtures, &result_root);
    let lock_path = result_root.join(".smoke-run.lock");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if fs::read_to_string(&lock_path)
            .map(|text| !text.trim().is_empty())
            .unwrap_or(false)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "first run never wrote the lock file at {}",
            lock_path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let second = spawn_run(&recipe, &fixtures, &result_root);
    let second_out = second.wait_with_output().expect("wait second run");
    let (_, second_err) = output_text(&second_out);
    assert!(!second_out.status.success(), "second run must fail");
    assert!(
        second_err.contains("another smoke run"),
        "expected lock conflict, got: {second_err}"
    );

    let first_out = first.wait_with_output().expect("wait first run");
    let (first_stdout, first_stderr) = output_text(&first_out);
    assert!(
        first_out.status.success(),
        "first run must still pass: {first_stdout}\n{first_stderr}"
    );
    let summary = fs::read_to_string(result_root.join("summary.json")).unwrap();
    let summary: serde_json::Value = serde_json::from_str(&summary).unwrap();
    assert_eq!(summary["cells"][0]["verdict"], "pass");

    // After the first run exits, the advisory lock is released.
    let third = spawn_run(&recipe, &fixtures, &result_root);
    let third_out = third.wait_with_output().expect("wait third run");
    assert!(
        third_out.status.success(),
        "sequential rerun must pass: {}",
        output_text(&third_out).1
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn concurrent_runs_on_different_result_roots_both_succeed() {
    let root = temp_root("different-roots");
    let (recipe, fixtures) = write_recipe(&root);
    let first_root = root.join("results-a");
    let second_root = root.join("results-b");

    let first = spawn_run(&recipe, &fixtures, &first_root);
    let second = spawn_run(&recipe, &fixtures, &second_root);
    let first_out = first.wait_with_output().expect("wait first run");
    let second_out = second.wait_with_output().expect("wait second run");
    assert!(
        first_out.status.success(),
        "first run failed: {}",
        output_text(&first_out).1
    );
    assert!(
        second_out.status.success(),
        "second run failed: {}",
        output_text(&second_out).1
    );
    for root in [&first_root, &second_root] {
        let summary: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join("summary.json")).unwrap()).unwrap();
        assert_eq!(summary["cells"][0]["verdict"], "pass");
        let result_path = summary["cells"][0]["result_path"]
            .as_str()
            .expect("result path");
        assert!(Path::new(result_path).exists(), "{result_path}");
    }
    let _ = fs::remove_dir_all(&root);
}
