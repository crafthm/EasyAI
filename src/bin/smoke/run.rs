//! Host orchestrator (`smoke run`): expands the recipe × image × mode ×
//! injection matrix, runs each cell in a disposable container via
//! `docker run --rm` (or directly on the host with `--image host`), collects
//! `result.json` and writes a summary report.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use easyai::catalog::Recipe;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Injection;

pub struct RunOptions {
    pub recipes: Vec<PathBuf>,
    pub method_id: Option<String>,
    pub images: Vec<String>,
    pub mode: String,
    pub injections: Vec<Injection>,
    pub fixtures: Option<PathBuf>,
    pub timeout_secs: u64,
    pub report: Option<PathBuf>,
    pub result_root: PathBuf,
    pub smoke_bin: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CellSummary {
    pub cell_id: String,
    pub recipe_id: String,
    pub recipe: String,
    pub method_id: Option<String>,
    pub image: String,
    pub mode: String,
    pub injection: Option<String>,
    pub verdict: String,
    pub duration_ms: u64,
    pub result_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub mode: String,
    pub cells: Vec<CellSummary>,
}

struct CellSpec {
    cell_id: String,
    recipe_id: String,
    recipe_path: PathBuf,
    method_id: Option<String>,
    image: String,
    mode: String,
    injection: Option<Injection>,
}

fn sanitize(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
            out.push(ch);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed: String = out.trim_matches('-').chars().take(64).collect();
    let trimmed = trimmed.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "cell".to_string()
    } else {
        trimmed
    }
}

fn short_hash(raw: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    hasher
        .finalize()
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Readable, filesystem/docker-safe id plus a short hash of the full input so
/// sanitization or truncation can never make two distinct cells collide.
fn cell_id_for(
    recipe_id: &str,
    method_part: &str,
    image: &str,
    mode: &str,
    injection_part: &str,
) -> String {
    let raw = format!("{recipe_id}-{method_part}-{image}-{mode}-{injection_part}");
    format!("{}-{}", sanitize(&raw), short_hash(&raw))
}

fn dedup<T: PartialEq + Clone>(items: &[T]) -> Vec<T> {
    let mut unique = Vec::new();
    for item in items {
        if !unique.contains(item) {
            unique.push(item.clone());
        }
    }
    unique
}

/// Exclusive advisory lock on `result_root`, so two concurrent `smoke run`
/// invocations cannot wipe each other's cell directories or summary.
struct RunLock {
    #[cfg(unix)]
    _file: fs::File,
    #[cfg(not(unix))]
    path: PathBuf,
}

#[cfg(not(unix))]
impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_run_lock(result_root: &Path) -> Result<RunLock, String> {
    fs::create_dir_all(result_root)
        .map_err(|err| format!("cannot create {}: {err}", result_root.display()))?;
    let path = result_root.join(".smoke-run.lock");
    #[cfg(unix)]
    {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::unix::io::AsRawFd;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                let holder = fs::read_to_string(&path).unwrap_or_default();
                let holder = holder.trim();
                return Err(if holder.is_empty() {
                    format!("another smoke run is using {}", result_root.display())
                } else {
                    format!(
                        "another smoke run (pid {holder}) is using {}",
                        result_root.display()
                    )
                });
            }
            return Err(format!("cannot lock {}: {err}", path.display()));
        }
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.flush();
        Ok(RunLock { _file: file })
    }
    #[cfg(not(unix))]
    {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::AlreadyExists {
                    format!("another smoke run is using {}", result_root.display())
                } else {
                    format!("cannot lock {}: {err}", path.display())
                }
            })?;
        Ok(RunLock { path })
    }
}

fn container_name(spec: &CellSpec) -> String {
    format!("easyai-smoke-{}-{}", spec.cell_id, std::process::id())
}

fn expand_matrix(
    recipes: &[(PathBuf, Recipe)],
    method_id: Option<&str>,
    images: &[String],
    mode: &str,
    injections: &[Injection],
) -> Vec<CellSpec> {
    let images: Vec<String> = if images.is_empty() {
        vec!["ubuntu:24.04".to_string()]
    } else {
        dedup(images)
    };
    let injections: Vec<Option<Injection>> = if injections.is_empty() {
        vec![None]
    } else {
        dedup(injections).into_iter().map(Some).collect()
    };
    let mut cells = Vec::new();
    for (path, recipe) in recipes {
        for image in &images {
            for injection in &injections {
                let injection_part = injection.map(|value| value.as_str()).unwrap_or("none");
                let method_part = method_id.unwrap_or("default");
                let cell_id = cell_id_for(&recipe.id, method_part, image, mode, injection_part);
                cells.push(CellSpec {
                    cell_id,
                    recipe_id: recipe.id.clone(),
                    recipe_path: path.clone(),
                    method_id: method_id.map(str::to_string),
                    image: image.clone(),
                    mode: mode.to_string(),
                    injection: *injection,
                });
            }
        }
    }
    cells
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Result<ExitStatus, String> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| format!("timeout {}s is too large", timeout.as_secs()))?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timed out after {}s", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => return Err(format!("cannot wait for process: {err}")),
        }
    }
}

fn resolve_fixtures(opts: &RunOptions, spec: &CellSpec) -> Result<Option<PathBuf>, String> {
    if spec.mode == "live" {
        return Ok(None);
    }
    if let Some(dir) = &opts.fixtures {
        return Ok(Some(dir.clone()));
    }
    let candidate = PathBuf::from("fixtures").join(&spec.recipe_id);
    if candidate.is_dir() {
        Ok(Some(candidate))
    } else {
        Err(format!(
            "pinned mode needs --fixtures <dir> or fixtures/{}/",
            spec.recipe_id
        ))
    }
}

fn drive_args(
    recipe: &str,
    result_dir: &str,
    spec: &CellSpec,
    fixtures: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "drive".to_string(),
        recipe.to_string(),
        "--result-dir".to_string(),
        result_dir.to_string(),
        "--image".to_string(),
        spec.image.clone(),
        "--mode".to_string(),
        spec.mode.clone(),
    ];
    if let Some(method_id) = &spec.method_id {
        args.push("--method".to_string());
        args.push(method_id.clone());
    }
    if let Some(dir) = fixtures {
        args.push("--fixtures".to_string());
        args.push(dir.to_string());
    }
    if let Some(injection) = spec.injection {
        args.push("--inject".to_string());
        args.push(injection.as_str().to_string());
    }
    args
}

fn run_cell(
    opts: &RunOptions,
    spec: &CellSpec,
    cell_dir: &Path,
    fixtures: Option<&Path>,
) -> Result<String, String> {
    let log_path = cell_dir.join("driver.log");
    let log_file = fs::File::create(&log_path)
        .map_err(|err| format!("cannot create {}: {err}", log_path.display()))?;
    let log_err = log_file
        .try_clone()
        .map_err(|err| format!("cannot clone log handle: {err}"))?;

    let mut command = if spec.image == "host" {
        let recipe = fs::canonicalize(&spec.recipe_path)
            .map_err(|err| format!("cannot resolve {}: {err}", spec.recipe_path.display()))?;
        let fixtures = fixtures
            .map(fs::canonicalize)
            .transpose()
            .map_err(|err| format!("cannot resolve fixtures dir: {err}"))?;
        let mut command = Command::new(&opts.smoke_bin);
        let args = drive_args(
            &recipe.to_string_lossy(),
            &cell_dir.to_string_lossy(),
            spec,
            fixtures
                .as_ref()
                .map(|dir| dir.to_string_lossy())
                .as_deref(),
        );
        command.args(args);
        command
    } else {
        let recipe = fs::canonicalize(&spec.recipe_path)
            .map_err(|err| format!("cannot resolve {}: {err}", spec.recipe_path.display()))?;
        let recipe_dir = recipe
            .parent()
            .ok_or_else(|| "recipe path has no parent directory".to_string())?;
        let recipe_name = recipe
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| "recipe file name is not valid UTF-8".to_string())?;
        let smoke_bin = fs::canonicalize(&opts.smoke_bin)
            .map_err(|err| format!("cannot resolve smoke binary: {err}"))?;
        let cell_dir = fs::canonicalize(cell_dir)
            .map_err(|err| format!("cannot resolve result dir: {err}"))?;
        let fixtures = fixtures
            .map(fs::canonicalize)
            .transpose()
            .map_err(|err| format!("cannot resolve fixtures dir: {err}"))?;
        let container_recipe = format!("/recipe/{recipe_name}");
        let args = drive_args(
            &container_recipe,
            "/result",
            spec,
            fixtures.as_ref().map(|_| "/fixtures"),
        );
        let mut command = Command::new("docker");
        command.args([
            "run",
            "--rm",
            "--init",
            "--name",
            &container_name(spec),
            "--workdir",
            "/work",
            "--memory",
            "4g",
            "--cpus",
            "2",
            "-v",
            &format!("{}:/smoke:ro", smoke_bin.display()),
            "-v",
            &format!("{}:/recipe:ro", recipe_dir.display()),
            "-v",
            &format!("{}:/result", cell_dir.display()),
        ]);
        if let Some(dir) = &fixtures {
            command.args(["-v", &format!("{}:/fixtures:ro", dir.display())]);
        }
        if std::env::var_os("GITHUB_TOKEN").is_some() {
            command.args(["-e", "GITHUB_TOKEN"]);
        }
        command.arg(&spec.image);
        command.arg("/smoke");
        command.args(args);
        command
    };

    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));
    let mut child = command.spawn().map_err(|err| {
        format!(
            "cannot start {}: {err}",
            if spec.image == "host" {
                "smoke drive"
            } else {
                "docker"
            }
        )
    })?;
    let status = match wait_with_timeout(&mut child, Duration::from_secs(opts.timeout_secs)) {
        Ok(status) => status,
        Err(err) => {
            if spec.image != "host" {
                // Killing the docker CLI on timeout does not stop the
                // container; remove it so the next run can reuse the name.
                let _ = Command::new("docker")
                    .args(["rm", "-f", &container_name(spec)])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            return Err(err);
        }
    };
    if !status.success() {
        return Err(format!(
            "driver exited with {} (see {})",
            status.code().unwrap_or(-1),
            log_path.display()
        ));
    }
    Ok(log_path.to_string_lossy().to_string())
}

fn write_reports(opts: &RunOptions, summary: &RunSummary) -> Result<(), String> {
    fs::create_dir_all(&opts.result_root)
        .map_err(|err| format!("cannot create {}: {err}", opts.result_root.display()))?;
    let json_path = opts.result_root.join("summary.json");
    let json = serde_json::to_string_pretty(summary).map_err(|err| err.to_string())?;
    fs::write(&json_path, json)
        .map_err(|err| format!("cannot write {}: {err}", json_path.display()))?;

    if let Some(report_path) = &opts.report {
        if let Some(parent) = report_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
            }
        }
        let mut md = String::from("# Smoke report\n\n");
        md.push_str("| cell | image | mode | injection | verdict |\n");
        md.push_str("|---|---|---|---|---|\n");
        for cell in &summary.cells {
            md.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                cell.cell_id,
                cell.image,
                cell.mode,
                cell.injection.as_deref().unwrap_or("-"),
                cell.verdict
            ));
        }
        let failures: Vec<&CellSummary> = summary
            .cells
            .iter()
            .filter(|cell| cell.verdict != "pass")
            .collect();
        if !failures.is_empty() {
            md.push_str("\n## Failures\n\n");
            for cell in failures {
                md.push_str(&format!("### {}\n\n", cell.cell_id));
                if let Some(error) = &cell.error {
                    md.push_str(&format!("- {error}\n"));
                }
                md.push_str(&format!("- result: `{}`\n\n", cell.result_path));
            }
        }
        fs::write(report_path, md)
            .map_err(|err| format!("cannot write {}: {err}", report_path.display()))?;

        let report_json = report_path.with_extension("json");
        if report_json != json_path {
            fs::write(
                &report_json,
                serde_json::to_string_pretty(summary).map_err(|err| err.to_string())?,
            )
            .map_err(|err| format!("cannot write {}: {err}", report_json.display()))?;
        }
    }
    Ok(())
}

pub fn run(opts: &RunOptions) -> Result<RunSummary, String> {
    let mut recipes = Vec::new();
    let mut seen_ids = std::collections::BTreeSet::new();
    for path in &opts.recipes {
        let text = fs::read_to_string(path)
            .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        let recipe: Recipe = serde_json::from_str(&text)
            .map_err(|err| format!("invalid recipe {}: {err}", path.display()))?;
        recipe
            .validate()
            .map_err(|err| format!("invalid recipe {}: {err}", path.display()))?;
        if !seen_ids.insert(recipe.id.clone()) {
            return Err(format!(
                "duplicate recipe id '{}' (check the recipe arguments)",
                recipe.id
            ));
        }
        recipes.push((path.clone(), recipe));
    }
    let cells = expand_matrix(
        &recipes,
        opts.method_id.as_deref(),
        &opts.images,
        &opts.mode,
        &opts.injections,
    );
    if cells.is_empty() {
        return Err("matrix expanded to zero cells".to_string());
    }
    let _lock = acquire_run_lock(&opts.result_root)?;

    let mut summaries = Vec::new();
    for spec in &cells {
        let cell_dir = opts.result_root.join(&spec.cell_id);
        let _ = fs::remove_dir_all(&cell_dir);
        fs::create_dir_all(&cell_dir)
            .map_err(|err| format!("cannot create {}: {err}", cell_dir.display()))?;
        let result_path = cell_dir.join("result.json");
        let started = Instant::now();
        let fixtures = resolve_fixtures(opts, spec);
        let run_result = match fixtures {
            Ok(fixtures) => run_cell(opts, spec, &cell_dir, fixtures.as_deref()),
            Err(err) => Err(err),
        };
        let mut error = run_result.err();
        let verdict = if error.is_some() {
            "error".to_string()
        } else {
            match fs::read_to_string(&result_path)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .and_then(|value| {
                    value
                        .get("verdict")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                }) {
                Some(verdict) => verdict,
                None => {
                    error.get_or_insert_with(|| {
                        format!("missing or invalid {}", result_path.display())
                    });
                    "error".to_string()
                }
            }
        };
        summaries.push(CellSummary {
            cell_id: spec.cell_id.clone(),
            recipe_id: spec.recipe_id.clone(),
            recipe: spec.recipe_path.to_string_lossy().to_string(),
            method_id: spec.method_id.clone(),
            image: spec.image.clone(),
            mode: spec.mode.clone(),
            injection: spec.injection.map(|value| value.as_str().to_string()),
            verdict,
            duration_ms: started.elapsed().as_millis() as u64,
            result_path: result_path.to_string_lossy().to_string(),
            error,
        });
    }

    let summary = RunSummary {
        mode: opts.mode.clone(),
        cells: summaries,
    };
    write_reports(opts, &summary)?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use easyai::catalog::Recipe;

    use super::{
        acquire_run_lock, cell_id_for, container_name, expand_matrix, run, write_reports,
        CellSummary, RunOptions, RunSummary,
    };
    use crate::Injection;

    fn recipe(id: &str) -> Recipe {
        let value = serde_json::json!({
            "id": id,
            "name": id,
            "platforms": ["linux-x86_64"],
            "methods": [{
                "id": "script",
                "kind": "script",
                "script": { "url": "https://example.invalid/install.sh", "shell": "sh" },
                "version": { "type": "github-release", "repo": "demo/demo" },
                "uninstall": { "remove_paths": ["{app_dir}"] }
            }]
        });
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn expands_default_matrix() {
        let recipes = vec![(PathBuf::from("a.json"), recipe("demo"))];
        let cells = expand_matrix(&recipes, Some("script"), &[], "pinned", &[]);
        assert_eq!(cells.len(), 1);
        assert!(cells[0]
            .cell_id
            .starts_with("demo-script-ubuntu-24.04-pinned-none-"));
        assert_eq!(cells[0].image, "ubuntu:24.04");
        assert!(cells[0].injection.is_none());
    }

    #[test]
    fn expands_images_and_injections() {
        let recipes = vec![(PathBuf::from("a.json"), recipe("demo"))];
        let images = vec!["ubuntu:24.04".to_string(), "fedora:latest".to_string()];
        let injections = vec![Injection::NetworkCut, Injection::HealthTimeout];
        let cells = expand_matrix(&recipes, None, &images, "live", &injections);
        assert_eq!(cells.len(), 4);
        let ids: Vec<&str> = cells.iter().map(|cell| cell.cell_id.as_str()).collect();
        assert!(ids
            .iter()
            .any(|id| id.starts_with("demo-default-ubuntu-24.04-live-network-cut-")));
        assert!(ids
            .iter()
            .any(|id| id.starts_with("demo-default-fedora-latest-live-health-timeout-")));
        let unique: std::collections::BTreeSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), 4);
    }

    #[test]
    fn writes_summary_json_and_markdown_report() {
        let root = std::env::temp_dir().join(format!("easyai-run-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let opts = RunOptions {
            recipes: Vec::new(),
            method_id: None,
            images: Vec::new(),
            mode: "pinned".to_string(),
            injections: Vec::new(),
            fixtures: None,
            timeout_secs: 10,
            report: Some(root.join("report.md")),
            result_root: root.join("results"),
            smoke_bin: PathBuf::from("smoke"),
        };
        let summary = RunSummary {
            mode: "pinned".to_string(),
            cells: vec![CellSummary {
                cell_id: "demo-script-ubuntu-24.04-pinned-none".to_string(),
                recipe_id: "demo".to_string(),
                recipe: "catalog/demo.json".to_string(),
                method_id: Some("script".to_string()),
                image: "ubuntu:24.04".to_string(),
                mode: "pinned".to_string(),
                injection: None,
                verdict: "pass".to_string(),
                duration_ms: 12,
                result_path: "results/demo/result.json".to_string(),
                error: None,
            }],
        };
        write_reports(&opts, &summary).unwrap();
        let md = fs::read_to_string(root.join("report.md")).unwrap();
        assert!(md.contains("| demo-script-ubuntu-24.04-pinned-none |"));
        let json = fs::read_to_string(root.join("results").join("summary.json")).unwrap();
        let parsed: RunSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.cells.len(), 1);
        assert!(root.join("report.json").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cell_ids_are_unique_for_long_and_sanitization_colliding_inputs() {
        let long_id = "a".repeat(90);
        let recipes = vec![
            (PathBuf::from("long.json"), recipe(&long_id)),
            (PathBuf::from("demo.json"), recipe("demo")),
        ];
        let images = vec![
            "registry.example.com/a:b".to_string(),
            "registry.example.com-a-b".to_string(),
        ];
        let cells = expand_matrix(
            &recipes,
            Some("script"),
            &images,
            "pinned",
            &[Injection::NetworkCut, Injection::HealthTimeout],
        );
        assert_eq!(cells.len(), 8);
        let unique: std::collections::BTreeSet<&str> =
            cells.iter().map(|cell| cell.cell_id.as_str()).collect();
        assert_eq!(unique.len(), 8);
        for cell in &cells {
            assert!(cell.cell_id.len() <= 80, "{}", cell.cell_id);
            assert!(!cell.cell_id.ends_with('-'));
        }
        assert_ne!(
            cell_id_for("demo", "script", "a:b", "pinned", "none"),
            cell_id_for("demo", "script", "a-b", "pinned", "none")
        );
    }

    #[test]
    fn deduplicates_repeated_images_and_injections() {
        let recipes = vec![(PathBuf::from("a.json"), recipe("demo"))];
        let images = vec!["ubuntu:24.04".to_string(), "ubuntu:24.04".to_string()];
        let injections = vec![Injection::Cancel, Injection::Cancel];
        let cells = expand_matrix(&recipes, None, &images, "pinned", &injections);
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].injection, Some(Injection::Cancel));
    }

    #[test]
    fn rejects_duplicate_recipe_ids() {
        let root = std::env::temp_dir().join(format!("easyai-run-dup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let value = serde_json::json!({
            "id": "demo",
            "name": "Demo",
            "platforms": ["linux-x86_64"],
            "methods": [{
                "id": "script",
                "kind": "script",
                "script": { "url": "https://example.invalid/install.sh", "shell": "sh" },
                "version": { "type": "github-release", "repo": "demo/demo" },
                "uninstall": { "remove_paths": ["{app_dir}"] }
            }]
        });
        let first = root.join("one.json");
        let second = root.join("two.json");
        let text = serde_json::to_string_pretty(&value).unwrap();
        fs::write(&first, &text).unwrap();
        fs::write(&second, &text).unwrap();
        let opts = RunOptions {
            recipes: vec![first, second],
            method_id: Some("script".to_string()),
            images: vec!["host".to_string()],
            mode: "pinned".to_string(),
            injections: Vec::new(),
            fixtures: None,
            timeout_secs: 10,
            report: None,
            result_root: root.join("results"),
            smoke_bin: PathBuf::from("smoke"),
        };
        let err = run(&opts).unwrap_err();
        assert!(err.contains("duplicate recipe id 'demo'"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_lock_rejects_concurrent_run_and_releases_on_drop() {
        let root = std::env::temp_dir().join(format!("easyai-run-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let first = acquire_run_lock(&root).unwrap();
        let err = acquire_run_lock(&root)
            .err()
            .expect("second lock must fail");
        assert!(err.contains("another smoke run"), "{err}");
        drop(first);
        let second = acquire_run_lock(&root).unwrap();
        drop(second);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn container_names_include_process_id() {
        let recipes = vec![(PathBuf::from("a.json"), recipe("demo"))];
        let cells = expand_matrix(&recipes, None, &[], "pinned", &[]);
        let name = container_name(&cells[0]);
        assert!(name.starts_with("easyai-smoke-demo-default-ubuntu-24.04-pinned-none-"));
        assert!(name.ends_with(&format!("-{}", std::process::id())));
    }

    #[test]
    fn rejects_recipe_that_fails_semantic_validation() {
        let root = std::env::temp_dir().join(format!("easyai-run-invalid-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("bad.json");
        let value = serde_json::json!({
            "id": "bad",
            "name": "Bad",
            "platforms": ["linux-x86_64"],
            "methods": [{ "id": "script", "kind": "script" }]
        });
        fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
        let opts = RunOptions {
            recipes: vec![path],
            method_id: None,
            images: vec!["host".to_string()],
            mode: "pinned".to_string(),
            injections: Vec::new(),
            fixtures: None,
            timeout_secs: 10,
            report: None,
            result_root: root.join("results"),
            smoke_bin: PathBuf::from("smoke"),
        };
        let err = run(&opts).unwrap_err();
        assert!(err.contains("invalid recipe"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }
}
