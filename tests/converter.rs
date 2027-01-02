#![cfg(feature = "smoke")]

//! Offline regression gate for the metadata converter (ROADMAP Phase 3).
//! Runs `smoke convert` over the recorded winget/Homebrew/Scoop fixtures and
//! checks that the generated catalog is reproducible and that failed
//! candidates never reach the output directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "easyai-converter-{label}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn converter_corpus_reproduces_catalog_and_passes_gate() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let input = root.join("tests/fixtures/converter");
    let work = temp_dir("corpus");
    let out = work.join("out");
    let report_path = work.join("report.json");
    let output = Command::new(env!("CARGO_BIN_EXE_smoke"))
        .arg("convert")
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .arg("--report")
        .arg(&report_path)
        .output()
        .expect("run smoke convert");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "smoke convert failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&report_path).unwrap()).unwrap();
    let converted = report["converted"].as_array().unwrap();
    assert!(converted.len() >= 50, "converted={}", converted.len());
    assert!(
        report["failed"].as_array().unwrap().is_empty(),
        "unexpected failures: {}",
        report["failed"]
    );

    let catalog = root.join("catalog");
    for entry in converted {
        let id = entry["id"].as_str().unwrap();
        let generated = fs::read_to_string(out.join(format!("{id}.json"))).unwrap();
        let committed_path = catalog.join(format!("{id}.json"));
        assert!(
            committed_path.exists(),
            "converted recipe '{id}' is missing from catalog/"
        );
        let committed = fs::read_to_string(&committed_path).unwrap();
        assert_eq!(
            generated, committed,
            "catalog/{id}.json is out of sync with `smoke convert`"
        );
    }

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn converter_conflict_is_reported_and_does_not_pollute_output() {
    let work = temp_dir("conflict");
    let input = work.join("input");
    fs::create_dir_all(&input).unwrap();
    let formula = |class: &str, token: &str| {
        format!(
            "class {class} < Formula\n  desc \"Demo {token}\"\n  homepage \"https://example.com/{token}\"\n  def install\n    bin.install \"{token}\"\n  end\nend\n"
        )
    };
    fs::write(input.join("foo-bar.rb"), formula("FooBar", "foo-bar")).unwrap();
    fs::write(input.join("foobar.rb"), formula("Foobar", "foobar")).unwrap();
    fs::write(input.join("good.rb"), formula("Good", "good")).unwrap();

    let out = work.join("out");
    let report_path = work.join("report.json");
    let output = Command::new(env!("CARGO_BIN_EXE_smoke"))
        .arg("convert")
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .arg("--report")
        .arg(&report_path)
        .output()
        .expect("run smoke convert");
    assert!(
        !output.status.success(),
        "conflicting ids must fail the conversion"
    );

    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&report_path).unwrap()).unwrap();
    let failed = report["failed"].as_array().unwrap();
    assert_eq!(failed.len(), 1);
    assert!(failed[0]["error"]
        .as_str()
        .unwrap()
        .contains("conflicting method"));
    assert!(!Path::new(&out.join("foo-bar.json")).exists());
    assert!(!Path::new(&out.join("foobar.json")).exists());
    assert!(Path::new(&out.join("good.json")).exists());

    let _ = fs::remove_dir_all(&work);
}
