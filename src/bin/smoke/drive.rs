//! In-container lifecycle driver (`smoke drive`).
//!
//! Drives the real engine (`lifecycle::{install,start,stop,uninstall}`) against
//! a recipe in a disposable environment, checks postconditions and residue, and
//! writes `result.json`. The same code is used by `smoke run` inside containers
//! and by unit tests on the host.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use easyai::catalog::{HealthCheck, Method, MethodKind, Recipe};
use easyai::events::EventSink;
use easyai::jobs::JobLogger;
use easyai::{artifact, db, lifecycle, methods, probe};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::fixture::{sha256_hex, FaultSource, FixtureEntry, FixtureIndex, FixtureSource};
use crate::Injection;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseResult {
    pub name: String,
    pub status: String,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssertionResult {
    pub name: String,
    pub pass: bool,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveResult {
    pub recipe_id: String,
    pub method_id: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub method_kind: String,
    pub image: String,
    pub mode: String,
    pub injection: Option<String>,
    pub phases: Vec<PhaseResult>,
    pub assertions: Vec<AssertionResult>,
    pub residue: Vec<String>,
    pub verified_scope: String,
    pub verdict: String,
}

pub struct DriveOptions {
    pub recipe_path: PathBuf,
    pub method_id: Option<String>,
    pub result_dir: PathBuf,
    pub image: String,
    pub mode: String,
    pub fixtures: Option<PathBuf>,
    pub injection: Option<Injection>,
}

struct CollectSink {
    events: Mutex<Vec<Value>>,
}

impl CollectSink {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }

    fn snapshot(&self) -> Vec<Value> {
        self.events
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default()
    }
}

impl EventSink for CollectSink {
    fn emit(&self, event: &str, payload: Value) {
        if let Ok(mut events) = self.events.lock() {
            events.push(serde_json::json!({ "event": event, "payload": payload }));
        }
    }
}

struct Recorder {
    phases: Vec<PhaseResult>,
    assertions: Vec<AssertionResult>,
}

impl Recorder {
    fn assertion(&mut self, name: &str, pass: bool, detail: impl Into<String>) {
        self.assertions.push(AssertionResult {
            name: name.to_string(),
            pass,
            detail: detail.into(),
        });
    }

    fn check(&mut self, name: &str, pass: bool, detail: impl Into<String>) -> bool {
        self.assertion(name, pass, detail);
        pass
    }
}

#[derive(Default, Clone)]
struct Snapshot {
    files: BTreeSet<String>,
    packages: BTreeSet<String>,
    docker: BTreeSet<String>,
    docker_available: bool,
}

fn watch_dirs() -> Vec<PathBuf> {
    if let Ok(raw) = std::env::var("SMOKE_WATCH_DIRS") {
        return raw
            .split(':')
            .filter(|item| !item.is_empty())
            .map(PathBuf::from)
            .collect();
    }
    let home = std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/root"));
    vec![
        PathBuf::from("/usr/local"),
        PathBuf::from("/opt"),
        PathBuf::from("/etc/systemd/system"),
        PathBuf::from("/etc/systemd/user"),
        home.join(".local/bin"),
        home.join(".local/share/applications"),
        home.join(".config/systemd/user"),
    ]
}

fn walk_files(root: &Path, out: &mut BTreeSet<String>, depth: usize) {
    if depth == 0 || out.len() > 20_000 {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        out.insert(path.to_string_lossy().to_string());
        if file_type.is_dir() && !file_type.is_symlink() {
            walk_files(&path, out, depth - 1);
        }
    }
}

fn run_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn package_snapshot() -> BTreeSet<String> {
    if let Some(out) = run_output("dpkg-query", &["-W", "-f=${Status}\\t${Package}\\n"]) {
        return out
            .lines()
            .filter(|line| line.contains(" installed"))
            .filter_map(|line| line.split('\t').nth(1))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
    }
    if let Some(out) = run_output("rpm", &["-qa", "--qf", "%{NAME}\\n"]) {
        return out
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
    }
    if let Some(out) = run_output("apk", &["info"]) {
        return out
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
    }
    if let Some(out) = run_output("pacman", &["-Qq"]) {
        return out
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
    }
    BTreeSet::new()
}

fn docker_snapshot() -> (BTreeSet<String>, bool) {
    let mut set = BTreeSet::new();
    if run_output("docker", &["version", "--format", "{{.Server.Version}}"]).is_none() {
        return (set, false);
    }
    if let Some(out) = run_output("docker", &["ps", "-a", "--format", "{{.Names}}"]) {
        for name in out.lines().map(str::trim).filter(|name| !name.is_empty()) {
            set.insert(format!("container:{name}"));
        }
    }
    if let Some(out) = run_output(
        "docker",
        &["images", "--format", "{{.Repository}}:{{.Tag}}"],
    ) {
        for image in out.lines().map(str::trim).filter(|name| !name.is_empty()) {
            set.insert(format!("image:{image}"));
        }
    }
    if let Some(out) = run_output("docker", &["volume", "ls", "--format", "{{.Name}}"]) {
        for volume in out.lines().map(str::trim).filter(|name| !name.is_empty()) {
            set.insert(format!("volume:{volume}"));
        }
    }
    (set, true)
}

impl Snapshot {
    fn capture() -> Self {
        let mut files = BTreeSet::new();
        for root in watch_dirs() {
            if root.exists() {
                files.insert(root.to_string_lossy().to_string());
                walk_files(&root, &mut files, 5);
            }
        }
        let (docker, docker_available) = docker_snapshot();
        Self {
            files,
            packages: package_snapshot(),
            docker,
            docker_available,
        }
    }
}

fn compute_residue(pre: &Snapshot, post: &Snapshot, keep_paths: &[PathBuf]) -> Vec<String> {
    let mut residue = Vec::new();
    for path in post.files.difference(&pre.files) {
        let candidate = PathBuf::from(path);
        if keep_paths
            .iter()
            .any(|keep| candidate == *keep || candidate.starts_with(keep))
        {
            continue;
        }
        residue.push(format!("file:{path}"));
    }
    for package in post.packages.difference(&pre.packages) {
        residue.push(format!("package:{package}"));
    }
    for item in post.docker.difference(&pre.docker) {
        residue.push(format!("docker:{item}"));
    }
    residue.sort();
    residue
}

fn expanded_keep_paths(
    method: &Method,
    record: &easyai::db::InstalledApp,
    app_data: &Path,
) -> Vec<PathBuf> {
    let app_dir = probe::app_dir(app_data, None, &record.app_id);
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    let Some(uninstall) = &method.uninstall else {
        return Vec::new();
    };
    uninstall
        .keep_paths
        .iter()
        .map(|raw| {
            let expanded = if let Some(rest) = raw.strip_prefix("~/") {
                format!("{home}/{rest}")
            } else if raw == "~" {
                home.clone()
            } else {
                raw.replace("$HOME", &home)
                    .replace("{app_dir}", &app_dir.to_string_lossy())
                    .replace("{install_dir}", &record.install_dir)
            };
            PathBuf::from(expanded)
        })
        .collect()
}

fn find_staging_leftovers(app_data: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![app_data.join("apps")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(".staging"))
            {
                found.push(path.display().to_string());
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            }
        }
    }
    found
}

fn is_real_version(version: &str) -> bool {
    let value = version.trim();
    !value.is_empty()
        && value != "portable"
        && value != "unknown"
        && !value.starts_with("http://")
        && !value.starts_with("https://")
}

fn bad_exit_recipe() -> Recipe {
    let value = serde_json::json!({
        "id": "smoke-bad-exit",
        "name": "Smoke bad exit",
        "platforms": ["linux-x86_64"],
        "methods": [{
            "id": "script",
            "kind": "script",
            "script": { "url": "https://fixture.invalid/bad-exit.sh", "shell": "sh" },
            "version": { "type": "github-release", "repo": "smoke/bad-exit" },
            "uninstall": { "remove_paths": ["{app_dir}"] }
        }]
    });
    serde_json::from_value(value).expect("bad-exit recipe is valid")
}

fn inject_health_timeout(method: &mut Method) {
    if let Some(service) = method.service.as_mut() {
        service.health = Some(HealthCheck::Http {
            url: "http://127.0.0.1:9/health".to_string(),
        });
        service.health_url = String::new();
        service.ready_timeout_ms = Some(800);
    }
}

struct ManagerStub {
    log: PathBuf,
    bin_dir: PathBuf,
}

struct StubGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl Drop for StubGuard {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

impl ManagerStub {
    fn activate(&self, method: &Method) -> StubGuard {
        const KEYS: [&str; 5] = [
            "PATH",
            "SMOKE_MANAGER_LOG",
            "SMOKE_STUB_BIN",
            "SMOKE_STUB_VERSION",
            "SMOKE_STUB_EXECUTABLE",
        ];
        let saved = KEYS
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let separator = if cfg!(windows) { ";" } else { ":" };
        let path = if old_path.is_empty() {
            self.bin_dir.display().to_string()
        } else {
            format!(
                "{}{separator}{}",
                self.bin_dir.display(),
                old_path.to_string_lossy()
            )
        };
        std::env::set_var("PATH", path);
        std::env::set_var("SMOKE_MANAGER_LOG", &self.log);
        std::env::set_var("SMOKE_STUB_BIN", &self.bin_dir);
        std::env::set_var("SMOKE_STUB_VERSION", "1.0.0");
        let executable = method
            .package
            .as_ref()
            .and_then(|package| package.executable.as_deref())
            .filter(|name| is_valid_command_name(name));
        match executable {
            Some(name) => std::env::set_var("SMOKE_STUB_EXECUTABLE", name),
            None => std::env::remove_var("SMOKE_STUB_EXECUTABLE"),
        }
        StubGuard { saved }
    }
}

fn is_valid_command_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with('-')
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

const STUB_MANAGER_SCRIPT: &str = r#"#!/bin/sh
prog="${0##*/}"
printf '%s %s\n' "$prog" "$*" >> "$SMOKE_MANAGER_LOG"
cmd="$1"
case "$cmd" in
  install|add)
    if [ -n "$SMOKE_STUB_EXECUTABLE" ]; then
      exe="$SMOKE_STUB_BIN/$SMOKE_STUB_EXECUTABLE"
      printf '#!/bin/sh\nexec sleep 60\n' > "$exe"
      chmod 755 "$exe"
      printf 'created %s\n' "$SMOKE_STUB_EXECUTABLE" >> "$SMOKE_MANAGER_LOG"
    fi
    exit 0
    ;;
  uninstall|remove)
    if [ -n "$SMOKE_STUB_EXECUTABLE" ]; then
      rm -f "$SMOKE_STUB_BIN/$SMOKE_STUB_EXECUTABLE"
    fi
    exit 0
    ;;
  list)
    if [ "$2" = "--versions" ] && [ -n "$3" ]; then
      printf '%s %s\n' "$3" "$SMOKE_STUB_VERSION"
    else
      printf '%s\n' "$SMOKE_STUB_VERSION"
    fi
    exit 0
    ;;
  info|show)
    printf 'Version: %s\n' "$SMOKE_STUB_VERSION"
    exit 0
    ;;
  *)
    printf '%s\n' "$SMOKE_STUB_VERSION"
    exit 0
    ;;
esac
"#;

fn setup_manager_stub(
    opts: &DriveOptions,
    workspace: &Path,
    method: &Method,
) -> Result<Option<ManagerStub>, String> {
    if opts.mode != "pinned" || method.kind != MethodKind::PackageManager {
        return Ok(None);
    }
    let Some(package) = &method.package else {
        return Ok(None);
    };
    if !matches!(package.manager.as_str(), "brew" | "winget" | "scoop") {
        return Ok(None);
    }
    let bin_dir = workspace.join("stub-bin");
    fs::create_dir_all(&bin_dir)
        .map_err(|err| format!("cannot create {}: {err}", bin_dir.display()))?;
    let script_path = bin_dir.join(&package.manager);
    fs::write(&script_path, STUB_MANAGER_SCRIPT)
        .map_err(|err| format!("cannot write {}: {err}", script_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("cannot chmod {}: {err}", script_path.display()))?;
    }
    Ok(Some(ManagerStub {
        log: workspace.join("stub-manager.log"),
        bin_dir,
    }))
}

fn setup_source(opts: &DriveOptions, workspace: &Path) -> Result<(), String> {
    let mut source: Arc<dyn artifact::ArtifactSource> = if let Some(dir) = &opts.fixtures {
        Arc::new(FixtureSource::from_dir(dir)?)
    } else {
        Arc::new(artifact::NetworkSource)
    };
    match opts.injection {
        Some(Injection::NetworkCut) | Some(Injection::Cancel) => {
            source = Arc::new(FaultSource::new(source, opts.injection.unwrap()));
        }
        Some(Injection::BadExit) => {
            let dir = workspace.join("fixtures");
            fs::create_dir_all(&dir).map_err(|err| format!("cannot create fixture dir: {err}"))?;
            let script = "#!/bin/sh\nexit 1\n";
            fs::write(dir.join("bad-exit.sh"), script)
                .map_err(|err| format!("cannot write fixture script: {err}"))?;
            let mut index = FixtureIndex::default();
            index.upsert(FixtureEntry {
                url: "https://fixture.invalid/bad-exit.sh".to_string(),
                status: None,
                final_url: None,
                file: "bad-exit.sh".to_string(),
                sha256: Some(sha256_hex(script.as_bytes())),
            });
            index.save(&dir)?;
            source = Arc::new(FixtureSource::from_dir(&dir)?);
        }
        _ => {}
    }
    artifact::set_source(source);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_phase(
    rec: &mut Recorder,
    sink: &Arc<CollectSink>,
    db_path: &Path,
    app_data: &Path,
    app_id: &str,
    method_id: &str,
    phase: &str,
    work: impl FnOnce(&mut JobLogger) -> Result<(), String>,
) -> Result<(), String> {
    let logs_dir = probe::logs_dir(app_data);
    let started = Instant::now();
    let log = JobLogger::create(
        sink.clone(),
        db_path,
        &logs_dir,
        app_id,
        phase,
        "smoke",
        Some(method_id),
        None,
    );
    let mut log = match log {
        Ok(log) => log,
        Err(err) => {
            rec.phases.push(PhaseResult {
                name: phase.to_string(),
                status: "fail".to_string(),
                duration_ms: started.elapsed().as_millis() as u64,
                log: None,
                error: Some(err.clone()),
            });
            return Err(err);
        }
    };
    let log_path = logs_dir.join(format!("{}.log", log.job_id));
    let outcome = work(&mut log);
    let _ = log.finish(outcome.clone());
    let duration_ms = started.elapsed().as_millis() as u64;
    rec.phases.push(PhaseResult {
        name: phase.to_string(),
        status: if outcome.is_ok() { "pass" } else { "fail" }.to_string(),
        duration_ms,
        log: Some(log_path.to_string_lossy().to_string()),
        error: outcome.as_ref().err().cloned(),
    });
    outcome
}

pub fn drive(opts: &DriveOptions) -> DriveResult {
    let mut rec = Recorder {
        phases: Vec::new(),
        assertions: Vec::new(),
    };
    let mut recipe_id = String::new();
    let mut method_id = String::new();
    let mut platform = String::new();
    let mut method_kind = String::new();
    let mut residue = Vec::new();
    let mut scope = String::new();
    let mut events = Vec::new();

    match drive_inner(
        opts,
        &mut rec,
        &mut recipe_id,
        &mut method_id,
        &mut platform,
        &mut method_kind,
        &mut residue,
        &mut scope,
        &mut events,
    ) {
        Ok(()) => {}
        Err(err) => rec.assertion("setup.ok", false, err),
    }

    let passed =
        !rec.assertions.is_empty() && rec.assertions.iter().all(|assertion| assertion.pass);
    let result = DriveResult {
        recipe_id,
        method_id,
        platform,
        method_kind,
        image: opts.image.clone(),
        mode: opts.mode.clone(),
        injection: opts
            .injection
            .map(|injection| injection.as_str().to_string()),
        phases: rec.phases,
        assertions: rec.assertions,
        residue,
        verified_scope: scope,
        verdict: if passed { "pass" } else { "fail" }.to_string(),
    };

    let _ = fs::create_dir_all(&opts.result_dir);
    if let Ok(text) = serde_json::to_string_pretty(&result) {
        let _ = fs::write(opts.result_dir.join("result.json"), text);
    }
    if let Ok(text) = serde_json::to_string_pretty(&events) {
        let _ = fs::write(opts.result_dir.join("events.json"), text);
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn drive_inner(
    opts: &DriveOptions,
    rec: &mut Recorder,
    recipe_id: &mut String,
    method_id: &mut String,
    platform: &mut String,
    method_kind: &mut String,
    residue: &mut Vec<String>,
    scope: &mut String,
    events: &mut Vec<Value>,
) -> Result<(), String> {
    let workspace = opts.result_dir.join("work");
    let _ = fs::remove_dir_all(&workspace);
    let app_data = workspace.join("app_data");
    let db_path = app_data.join("easyai.db");
    fs::create_dir_all(&app_data).map_err(|err| format!("cannot create workspace: {err}"))?;
    db::init(&db_path).map_err(|err| format!("cannot initialize db: {err}"))?;

    let text = fs::read_to_string(&opts.recipe_path)
        .map_err(|err| format!("cannot read {}: {err}", opts.recipe_path.display()))?;
    let mut recipe: Recipe =
        serde_json::from_str(&text).map_err(|err| format!("invalid recipe: {err}"))?;
    if opts.injection == Some(Injection::BadExit) {
        recipe = bad_exit_recipe();
    }
    *recipe_id = recipe.id.clone();

    let selected = if opts.injection == Some(Injection::BadExit) {
        recipe
            .default_method()
            .cloned()
            .ok_or_else(|| "bad-exit recipe has no methods".to_string())?
    } else {
        match &opts.method_id {
            Some(id) => recipe
                .method(id)
                .cloned()
                .ok_or_else(|| format!("unknown method '{id}'"))?,
            None => recipe
                .default_method()
                .cloned()
                .ok_or_else(|| "recipe has no methods".to_string())?,
        }
    };
    *method_id = selected.id.clone();
    let mut method = selected;
    if opts.injection == Some(Injection::HealthTimeout) {
        inject_health_timeout(&mut method);
    }
    *platform = probe::current_platform_id().unwrap_or_else(|_| "unknown".to_string());
    *method_kind = method.kind.as_str().to_string();
    *scope = format!("{} / {} / {}", *platform, opts.image, *method_kind);

    setup_source(opts, &workspace)?;
    let stub = setup_manager_stub(opts, &workspace, &method)?;
    let _stub_guard = stub.as_ref().map(|stub| stub.activate(&method));

    let pre = Snapshot::capture();
    let sink = Arc::new(CollectSink::new());
    let result = drive_flow(
        opts,
        rec,
        &sink,
        &db_path,
        &app_data,
        &recipe,
        &method,
        stub.as_ref(),
        &pre,
        residue,
    );
    *events = sink.snapshot();
    result
}

#[allow(clippy::too_many_arguments)]
fn drive_flow(
    opts: &DriveOptions,
    rec: &mut Recorder,
    sink: &Arc<CollectSink>,
    db_path: &Path,
    app_data: &Path,
    recipe: &Recipe,
    method: &Method,
    stub: Option<&ManagerStub>,
    pre: &Snapshot,
    residue: &mut Vec<String>,
) -> Result<(), String> {
    let app_dir = probe::app_dir(app_data, None, &recipe.id);

    if matches!(
        opts.injection,
        Some(Injection::NetworkCut) | Some(Injection::Cancel) | Some(Injection::BadExit)
    ) {
        let outcome = run_phase(
            rec,
            sink,
            db_path,
            app_data,
            &recipe.id,
            &method.id,
            "install",
            |log| lifecycle::install(sink.as_ref(), db_path, app_data, None, recipe, method, log),
        );
        rec.check(
            "inject.install_failed",
            outcome.is_err(),
            outcome
                .as_ref()
                .err()
                .cloned()
                .unwrap_or_else(|| "install unexpectedly succeeded".to_string()),
        );
        let installed = db::get_installed(db_path, &recipe.id).ok().flatten();
        rec.check("inject.no_record", installed.is_none(), "");
        rec.check(
            "inject.app_dir_cleaned",
            !app_dir.exists(),
            app_dir.display().to_string(),
        );
        let leftovers = find_staging_leftovers(app_data);
        rec.check(
            "inject.no_staging_leftover",
            leftovers.is_empty(),
            leftovers.join(", "),
        );
        let post = Snapshot::capture();
        *residue = compute_residue(pre, &post, &[]);
        rec.check("residue.empty", residue.is_empty(), residue.join(", "));
        return Ok(());
    }

    let install_outcome = run_phase(
        rec,
        sink,
        db_path,
        app_data,
        &recipe.id,
        &method.id,
        "install",
        |log| lifecycle::install(sink.as_ref(), db_path, app_data, None, recipe, method, log),
    );
    if let Err(err) = &install_outcome {
        rec.assertion("install.ok", false, err.clone());
        return Ok(());
    }
    rec.assertion("install.ok", true, "");

    let record = db::get_installed(db_path, &recipe.id)
        .map_err(|err| format!("cannot read installed record: {err}"))?;
    rec.check("install.record_exists", record.is_some(), "");
    let Some(record) = record else {
        return Ok(());
    };
    rec.check(
        "install.version_real",
        is_real_version(&record.version),
        format!("version={}", record.version),
    );
    if matches!(
        method.kind,
        MethodKind::Release
            | MethodKind::Portable
            | MethodKind::Language
            | MethodKind::Script
            | MethodKind::Source
            | MethodKind::Vcs
    ) {
        rec.check(
            "install.app_dir_exists",
            !record.install_dir.is_empty() && Path::new(&record.install_dir).exists(),
            record.install_dir.clone(),
        );
    }

    let keep_paths = expanded_keep_paths(method, &record, app_data);

    let (startable, reason) = lifecycle::start_status(db_path, recipe, Some(&record));
    if !startable {
        rec.phases.push(PhaseResult {
            name: "start".to_string(),
            status: "skipped".to_string(),
            duration_ms: 0,
            log: None,
            error: reason,
        });
        rec.phases.push(PhaseResult {
            name: "stop".to_string(),
            status: "skipped".to_string(),
            duration_ms: 0,
            log: None,
            error: None,
        });
    } else {
        let start_outcome = run_phase(
            rec,
            sink,
            db_path,
            app_data,
            &recipe.id,
            &method.id,
            "start",
            |log| lifecycle::start(sink.as_ref(), db_path, app_data, None, recipe, method, log),
        );
        if opts.injection == Some(Injection::HealthTimeout) {
            rec.check(
                "inject.start_failed",
                start_outcome.is_err(),
                start_outcome
                    .as_ref()
                    .err()
                    .cloned()
                    .unwrap_or_else(|| "start unexpectedly succeeded".to_string()),
            );
            let running = methods::is_running(method, &record, app_data);
            rec.check("inject.process_not_running", !running, "");
            let cleanup = run_phase(
                rec,
                sink,
                db_path,
                app_data,
                &recipe.id,
                &method.id,
                "uninstall",
                |log| {
                    lifecycle::uninstall(
                        sink.as_ref(),
                        db_path,
                        app_data,
                        None,
                        recipe,
                        method,
                        log,
                    )
                },
            );
            rec.check(
                "inject.cleanup",
                cleanup.is_ok(),
                cleanup.as_ref().err().cloned().unwrap_or_default(),
            );
            let post = Snapshot::capture();
            *residue = compute_residue(pre, &post, &keep_paths);
            rec.check("residue.empty", residue.is_empty(), residue.join(", "));
            return Ok(());
        }

        rec.check(
            "start.ok",
            start_outcome.is_ok(),
            start_outcome.as_ref().err().cloned().unwrap_or_default(),
        );
        if start_outcome.is_ok() {
            rec.check(
                "start.running",
                methods::is_running(method, &record, app_data),
                "",
            );
            if methods::has_health(method) {
                rec.check(
                    "start.healthy",
                    methods::health_for(method, &record, app_data),
                    "health check",
                );
            } else {
                rec.assertion("start.healthy", true, "not monitored");
            }
            let stop_outcome = run_phase(
                rec,
                sink,
                db_path,
                app_data,
                &recipe.id,
                &method.id,
                "stop",
                |log| lifecycle::stop(sink.as_ref(), db_path, app_data, None, recipe, method, log),
            );
            rec.check(
                "stop.ok",
                stop_outcome.is_ok(),
                stop_outcome.as_ref().err().cloned().unwrap_or_default(),
            );
            rec.check(
                "stop.not_running",
                !methods::is_running(method, &record, app_data),
                "",
            );
        }
    }

    let kept_before: Vec<(PathBuf, bool)> = keep_paths
        .iter()
        .map(|path| (path.clone(), path.exists()))
        .collect();

    let uninstall_outcome = run_phase(
        rec,
        sink,
        db_path,
        app_data,
        &recipe.id,
        &method.id,
        "uninstall",
        |log| {
            lifecycle::uninstall(sink.as_ref(), db_path, app_data, None, recipe, method, log)?;
            // Repeating uninstall must be a no-op rather than an error.
            lifecycle::uninstall(sink.as_ref(), db_path, app_data, None, recipe, method, log)
        },
    );
    rec.check(
        "uninstall.ok",
        uninstall_outcome.is_ok(),
        uninstall_outcome
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_default(),
    );
    rec.check(
        "uninstall.repeat_ok",
        uninstall_outcome.is_ok(),
        "second uninstall call must succeed",
    );
    if uninstall_outcome.is_ok() {
        let installed = db::get_installed(db_path, &recipe.id).ok().flatten();
        rec.check("uninstall.record_removed", installed.is_none(), "");
        rec.check(
            "uninstall.app_dir_removed",
            !app_dir.exists(),
            app_dir.display().to_string(),
        );
        let preserved = kept_before
            .iter()
            .all(|(path, existed)| !existed || path.exists());
        rec.check(
            "uninstall.keep_paths_preserved",
            preserved,
            format!(
                "{} keep path(s) existed before uninstall",
                kept_before.iter().filter(|(_, existed)| *existed).count()
            ),
        );
    }

    let post = Snapshot::capture();
    if method.kind == MethodKind::PackageManager {
        if let Some(package) = &method.package {
            let still_present = post.packages.contains(&package.package)
                && !pre.packages.contains(&package.package);
            rec.check(
                "uninstall.package_removed",
                !still_present,
                format!("package={}", package.package),
            );
        }
    }
    if let Some(stub) = stub {
        let log = fs::read_to_string(&stub.log).unwrap_or_default();
        let manager = method
            .package
            .as_ref()
            .map(|package| package.manager.as_str())
            .unwrap_or("");
        let package_name = method
            .package
            .as_ref()
            .map(|package| package.package.as_str())
            .unwrap_or("");
        let invoked = |verbs: &[&str]| {
            log.lines().any(|line| {
                let mut parts = line.split_whitespace();
                let program = parts.next().unwrap_or("");
                let subcommand = parts.next().unwrap_or("");
                program == manager && verbs.contains(&subcommand) && line.contains(package_name)
            })
        };
        rec.check(
            "package_manager.install_command",
            invoked(&["install", "add"]),
            format!("package={package_name}"),
        );
        rec.check(
            "package_manager.uninstall_command",
            invoked(&["uninstall", "remove"]),
            format!("package={package_name}"),
        );
    }
    if method.kind == MethodKind::Container {
        let container = format!("container:easyai-{}", recipe.id);
        let removed = !post.docker.contains(&container);
        rec.check(
            "uninstall.container_removed",
            !post.docker_available || removed,
            if post.docker_available {
                container
            } else {
                "docker CLI unavailable; skipped".to_string()
            },
        );
    }

    *residue = compute_residue(pre, &post, &keep_paths);
    rec.check("residue.empty", residue.is_empty(), residue.join(", "));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use easyai::catalog::Recipe;

    use super::{drive, DriveOptions};
    use crate::fixture::{sha256_hex, FixtureEntry, FixtureIndex};
    use crate::Injection;

    /// The engine's ArtifactSource seam is process-global; tests that swap it
    /// must not run concurrently.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("easyai-drive-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    /// Builds a tiny release fixture: an archive with `bin/demo`, served from a
    /// recorded GitHub release API response.
    fn demo_fixture(root: &Path) -> (PathBuf, PathBuf) {
        let fixtures = root.join("fixtures");
        fs::create_dir_all(&fixtures).unwrap();
        let script = b"#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo demo 1.0.0; exit 0; fi\nexec sleep 30\n";
        let archive_path = fixtures.join("demo-linux-x86_64.tar.gz");
        {
            let file = fs::File::create(&archive_path).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(script.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "bin/demo", &script[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let archive_bytes = fs::read(&archive_path).unwrap();
        let asset_url =
            "https://github.com/demo/demo/releases/download/v1.0.0/demo-linux-x86_64.tar.gz";
        let api = serde_json::json!({
            "tag_name": "v1.0.0",
            "assets": [{
                "name": "demo-linux-x86_64.tar.gz",
                "browser_download_url": asset_url
            }]
        });
        let api_file = "demo-demo-releases-latest.json";
        fs::write(
            fixtures.join(api_file),
            serde_json::to_string(&api).unwrap(),
        )
        .unwrap();
        let mut index = FixtureIndex::default();
        index.upsert(FixtureEntry {
            url: "https://api.github.com/repos/demo/demo/releases/latest".to_string(),
            status: Some(200),
            final_url: None,
            file: api_file.to_string(),
            sha256: None,
        });
        index.upsert(FixtureEntry {
            url: asset_url.to_string(),
            status: None,
            final_url: None,
            file: "demo-linux-x86_64.tar.gz".to_string(),
            sha256: Some(sha256_hex(&archive_bytes)),
        });
        index.save(&fixtures).unwrap();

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
                "service": { "command": ["{install_dir}/bin/demo"] },
                "uninstall": { "keep_paths": ["~/easyai-smoke-keep-test"] }
            }]
        });
        let recipe: Recipe = serde_json::from_value(recipe).unwrap();
        recipe.validate().unwrap();
        let recipe_path = root.join("demo.json");
        fs::write(&recipe_path, serde_json::to_string_pretty(&recipe).unwrap()).unwrap();
        (recipe_path, fixtures)
    }

    fn options(
        root: &Path,
        recipe_path: &Path,
        fixtures: &Path,
        injection: Option<Injection>,
    ) -> DriveOptions {
        DriveOptions {
            recipe_path: recipe_path.to_path_buf(),
            method_id: Some("release-linux".to_string()),
            result_dir: root.join("result"),
            image: "host".to_string(),
            mode: "pinned".to_string(),
            fixtures: Some(fixtures.to_path_buf()),
            injection,
        }
    }

    #[test]
    fn drives_full_lifecycle_with_fixture() {
        let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
        let root = temp_root("lifecycle");
        let (recipe_path, fixtures) = demo_fixture(&root);
        let result = drive(&options(&root, &recipe_path, &fixtures, None));
        assert_eq!(result.verdict, "pass", "{:#?}", result);
        assert!(result.residue.is_empty(), "{:?}", result.residue);
        let names: Vec<&str> = result
            .phases
            .iter()
            .map(|phase| phase.name.as_str())
            .collect();
        assert_eq!(names, vec!["install", "start", "stop", "uninstall"]);
        assert!(result
            .assertions
            .iter()
            .any(|assertion| assertion.name == "uninstall.keep_paths_preserved"));
        assert!(result
            .assertions
            .iter()
            .any(|assertion| assertion.name == "uninstall.repeat_ok" && assertion.pass));
        assert!(result.verified_scope.contains("host"));
        assert!(root.join("result").join("result.json").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn network_cut_fails_install_and_cleans_up() {
        let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
        let root = temp_root("network-cut");
        let (recipe_path, fixtures) = demo_fixture(&root);
        let result = drive(&options(
            &root,
            &recipe_path,
            &fixtures,
            Some(Injection::NetworkCut),
        ));
        assert_eq!(result.verdict, "pass", "{:#?}", result);
        assert!(result
            .assertions
            .iter()
            .any(|assertion| assertion.name == "inject.install_failed" && assertion.pass));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cancel_mid_download_cleans_up() {
        let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
        let root = temp_root("cancel");
        let (recipe_path, fixtures) = demo_fixture(&root);
        let result = drive(&options(
            &root,
            &recipe_path,
            &fixtures,
            Some(Injection::Cancel),
        ));
        assert_eq!(result.verdict, "pass", "{:#?}", result);
        assert!(result
            .assertions
            .iter()
            .any(|assertion| assertion.name == "inject.install_failed" && assertion.pass));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bad_exit_fails_install_and_cleans_up() {
        let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
        let root = temp_root("bad-exit");
        let (recipe_path, fixtures) = demo_fixture(&root);
        let result = drive(&options(
            &root,
            &recipe_path,
            &fixtures,
            Some(Injection::BadExit),
        ));
        assert_eq!(result.verdict, "pass", "{:#?}", result);
        assert_eq!(result.recipe_id, "smoke-bad-exit");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn health_timeout_fails_start_and_stops_process() {
        let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
        let root = temp_root("health-timeout");
        let (recipe_path, fixtures) = demo_fixture(&root);
        let result = drive(&options(
            &root,
            &recipe_path,
            &fixtures,
            Some(Injection::HealthTimeout),
        ));
        assert_eq!(result.verdict, "pass", "{:#?}", result);
        assert!(result
            .assertions
            .iter()
            .any(|assertion| assertion.name == "inject.start_failed" && assertion.pass));
        assert!(result
            .assertions
            .iter()
            .any(|assertion| assertion.name == "inject.process_not_running" && assertion.pass));
        let _ = fs::remove_dir_all(&root);
    }
}
