//! `smoke infer`: offline regression corpus for the import inference chain
//! (ROADMAP Phase 2).
//!
//! The corpus lives in `tests/fixtures/inference/`: each repository case points
//! at fixtures recorded by `smoke record --inference`, which are replayed
//! through the engine's `ArtifactSource` seam. Start-command/health cases run
//! against recorded `--help` fixture scripts. No network access is used.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use easyai::artifact;
use easyai::catalog::{self, DetachMode, Method, Recipe};
use easyai::start_detect;
use serde::{Deserialize, Serialize};

use super::fixture::FixtureSource;

pub struct InferOptions {
    pub corpus: PathBuf,
    pub report: Option<PathBuf>,
    pub baseline: PathBuf,
    pub update_baseline: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct Dimensions {
    #[serde(default)]
    language: String,
    #[serde(default)]
    release_format: String,
    #[serde(default)]
    service_shape: String,
    #[serde(default)]
    readme_style: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct CaseExpect {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    methods: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cli: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
struct Case {
    id: String,
    repo: String,
    #[serde(default = "default_platform")]
    platform: String,
    #[serde(default)]
    fixture: Option<String>,
    #[serde(default)]
    dimensions: Dimensions,
    #[serde(default)]
    expect: CaseExpect,
}

fn default_platform() -> String {
    "linux-x86_64".to_string()
}

#[derive(Debug, Clone, Deserialize)]
struct StartCase {
    id: String,
    app_name: String,
    script: String,
    #[serde(default)]
    expect: StartExpect,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct StartExpect {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    top_command: Option<Vec<String>>,
    /// Checks health/detach/stop against the candidate with this command
    /// instead of the first candidate (for daemonizing candidates that sort
    /// below the bare executable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    health: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detach: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop_command: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
struct Corpus {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    cases: Vec<Case>,
    #[serde(default)]
    start_cases: Vec<StartCase>,
}

fn default_version() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct MethodSnapshot {
    id: String,
    kind: String,
    prefer: i32,
    os: Vec<String>,
    arch: Vec<String>,
    runtime: Vec<String>,
    manager: Vec<String>,
    launch: Option<Vec<String>>,
    service_command: Option<Vec<String>>,
    health: Option<String>,
    version_kind: Option<String>,
    script_url: Option<String>,
    image: Option<String>,
    package: Option<String>,
    language: Option<String>,
    source_asset: Vec<(String, String)>,
}

fn method_snapshot(method: &Method) -> MethodSnapshot {
    let mut source_asset: Vec<(String, String)> = method
        .source
        .as_ref()
        .map(|source| {
            source
                .asset
                .iter()
                .map(|(platform, asset)| (platform.clone(), asset.clone()))
                .collect()
        })
        .unwrap_or_default();
    source_asset.sort();
    let mut os = method.when.os.clone();
    os.sort();
    let mut arch = method.when.arch.clone();
    arch.sort();
    let mut runtime = method.when.runtime.clone();
    runtime.sort();
    let mut manager = method.when.manager.clone();
    manager.sort();
    MethodSnapshot {
        id: method.id.clone(),
        kind: method.kind.as_str().to_string(),
        prefer: method.prefer,
        os,
        arch,
        runtime,
        manager,
        launch: method.launch.clone(),
        service_command: method
            .service
            .as_ref()
            .map(|service| service.command.clone()),
        health: method
            .service
            .as_ref()
            .map(|_| method.effective_health().label().to_string()),
        version_kind: method.version.as_ref().map(|version| version.kind.clone()),
        script_url: method.script.as_ref().map(|script| script.url.clone()),
        image: method.image.as_ref().map(|image| image.image.clone()),
        package: method
            .package
            .as_ref()
            .map(|package| package.package.clone()),
        language: method.language.as_ref().map(|language| {
            format!(
                "{}:{}:{}",
                language.ecosystem,
                language.manager.as_deref().unwrap_or(""),
                language.package
            )
        }),
        source_asset,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CaseSnapshot {
    usable: bool,
    supported: bool,
    detected_platforms: Vec<String>,
    methods: Vec<MethodSnapshot>,
    launch: Option<String>,
    category: Option<String>,
    cli: Vec<String>,
    usage_inferred: bool,
    warnings: Vec<String>,
}

fn case_snapshot(recipe: &Recipe, preview: &catalog::RecipePreview) -> CaseSnapshot {
    let usage = recipe.usage.as_ref();
    CaseSnapshot {
        usable: !preview.unusable,
        supported: preview.supported,
        detected_platforms: preview.detected_platforms.clone(),
        methods: recipe.methods.iter().map(method_snapshot).collect(),
        launch: usage.and_then(|usage| usage.launch.as_ref().map(|launch| launch.command.clone())),
        category: recipe
            .category
            .map(|category| category.as_str().to_string()),
        cli: usage
            .map(|usage| usage.cli.iter().map(|item| item.command.clone()).collect())
            .unwrap_or_default(),
        usage_inferred: usage.is_some_and(|usage| usage.inferred),
        warnings: preview.warnings.clone(),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct StartCandidateSnapshot {
    command: Vec<String>,
    health: String,
    detach: String,
    confidence: String,
    stop_command: Option<Vec<String>>,
}

fn detach_name(detach: DetachMode) -> &'static str {
    match detach {
        DetachMode::Foreground => "foreground",
        DetachMode::Daemonize => "daemonize",
    }
}

fn start_snapshot(candidates: &[start_detect::StartCandidate]) -> Vec<StartCandidateSnapshot> {
    candidates
        .iter()
        .map(|candidate| StartCandidateSnapshot {
            command: candidate.command.clone(),
            health: candidate.health.label().to_string(),
            detach: detach_name(candidate.detach).to_string(),
            confidence: candidate.confidence.clone(),
            stop_command: candidate.stop_command.clone(),
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Ratio {
    total: usize,
    correct: usize,
    accuracy: f64,
}

impl Ratio {
    fn from_counts(total: usize, correct: usize) -> Self {
        Self {
            total,
            correct,
            accuracy: if total == 0 {
                1.0
            } else {
                correct as f64 / total as f64
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct FalsePositiveRate {
    predicted: usize,
    unexpected: usize,
    rate: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Metrics {
    method_selection: Ratio,
    start_command: Ratio,
    false_positive: FalsePositiveRate,
    health: Ratio,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Check {
    case: String,
    name: String,
    pass: bool,
    detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Baseline {
    version: u32,
    metrics: Metrics,
    cases: BTreeMap<String, CaseSnapshot>,
    start_cases: BTreeMap<String, Vec<StartCandidateSnapshot>>,
}

#[derive(Debug, Clone, Serialize)]
struct CaseReport {
    id: String,
    repo: String,
    platform: String,
    dimensions: Dimensions,
    expect: CaseExpect,
    actual: CaseSnapshot,
}

#[derive(Debug, Clone, Serialize)]
struct StartCaseReport {
    id: String,
    app_name: String,
    expect: StartExpect,
    actual: Vec<StartCandidateSnapshot>,
}

#[derive(Debug, Clone, Serialize)]
struct Report {
    version: u32,
    metrics: Metrics,
    checks: Vec<Check>,
    baseline_changes: Vec<String>,
    cases: Vec<CaseReport>,
    start_cases: Vec<StartCaseReport>,
}

fn temp_dir(name: &str, index: usize) -> PathBuf {
    std::env::temp_dir().join(format!(
        "easyai-infer-{}-{}-{name}",
        std::process::id(),
        index
    ))
}

fn method_ids(snapshot: &CaseSnapshot) -> Vec<String> {
    let mut ids: Vec<String> = snapshot
        .methods
        .iter()
        .map(|method| method.id.clone())
        .collect();
    ids.sort();
    ids
}

fn sorted_strings(values: &[String]) -> Vec<String> {
    let mut sorted = values.to_vec();
    sorted.sort();
    sorted
}

fn check_case(case: &Case, snapshot: &CaseSnapshot, checks: &mut Vec<Check>) {
    let mut push = |name: &str, pass: bool, detail: String| {
        checks.push(Check {
            case: case.id.clone(),
            name: name.to_string(),
            pass,
            detail,
        });
    };
    if let Some(expected) = &case.expect.methods {
        let expected = sorted_strings(expected);
        let actual = method_ids(snapshot);
        push(
            "methods",
            actual == expected,
            format!("expected {expected:?}, got {actual:?}"),
        );
    }
    if let Some(expected) = &case.expect.launch {
        push(
            "launch",
            snapshot.launch.as_deref() == Some(expected.as_str()),
            format!("expected {expected:?}, got {:?}", snapshot.launch),
        );
    }
    if let Some(expected) = &case.expect.category {
        push(
            "category",
            snapshot.category.as_deref() == Some(expected.as_str()),
            format!("expected {expected:?}, got {:?}", snapshot.category),
        );
    }
    if let Some(expected) = &case.expect.cli {
        let expected = sorted_strings(expected);
        let actual = sorted_strings(&snapshot.cli);
        push(
            "cli",
            actual == expected,
            format!("expected {expected:?}, got {actual:?}"),
        );
    }
}

#[cfg(unix)]
fn run_start_case(
    corpus_dir: &Path,
    case: &StartCase,
    index: usize,
) -> Result<Vec<StartCandidateSnapshot>, String> {
    use std::os::unix::fs::PermissionsExt;

    let script_path = corpus_dir.join(&case.script);
    let script = fs::read(&script_path)
        .map_err(|err| format!("cannot read {}: {err}", script_path.display()))?;
    let directory = temp_dir(&format!("start-{}", case.id), index);
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory)
        .map_err(|err| format!("cannot create {}: {err}", directory.display()))?;
    let binary = directory.join(&case.app_name);
    fs::write(&binary, script)
        .map_err(|err| format!("cannot write {}: {err}", binary.display()))?;
    let mut permissions = fs::metadata(&binary)
        .map_err(|err| format!("cannot stat {}: {err}", binary.display()))?
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&binary, permissions)
        .map_err(|err| format!("cannot chmod {}: {err}", binary.display()))?;
    let candidates = start_detect::detect_candidates(&directory, &case.app_name);
    let _ = fs::remove_dir_all(&directory);
    Ok(start_snapshot(&candidates))
}

#[cfg(not(unix))]
fn run_start_case(
    _corpus_dir: &Path,
    _case: &StartCase,
    _index: usize,
) -> Result<Vec<StartCandidateSnapshot>, String> {
    Err("start-command inference fixtures require a Unix host".to_string())
}

fn check_start_case(case: &StartCase, actual: &[StartCandidateSnapshot], checks: &mut Vec<Check>) {
    let top = actual.first();
    let target = match &case.expect.command {
        Some(command) => actual
            .iter()
            .find(|candidate| &candidate.command == command),
        None => top,
    };
    let mut push = |name: &str, pass: bool, detail: String| {
        checks.push(Check {
            case: case.id.clone(),
            name: name.to_string(),
            pass,
            detail,
        });
    };
    if let Some(expected) = &case.expect.top_command {
        let actual_command = top.map(|candidate| candidate.command.clone());
        push(
            "start.command",
            actual_command.as_ref() == Some(expected),
            format!("expected {expected:?}, got {actual_command:?}"),
        );
    }
    if let Some(expected) = &case.expect.command {
        let present = actual
            .iter()
            .any(|candidate| &candidate.command == expected);
        push(
            "start.candidate",
            present,
            format!(
                "expected candidate {expected:?} in {:?}",
                actual.iter().map(|c| &c.command).collect::<Vec<_>>()
            ),
        );
    }
    if let Some(expected) = &case.expect.health {
        let actual_health = target.map(|candidate| candidate.health.clone());
        push(
            "start.health",
            actual_health.as_deref() == Some(expected.as_str()),
            format!("expected {expected:?}, got {actual_health:?}"),
        );
    }
    if let Some(expected) = &case.expect.detach {
        let actual_detach = target.map(|candidate| candidate.detach.clone());
        push(
            "start.detach",
            actual_detach.as_deref() == Some(expected.as_str()),
            format!("expected {expected:?}, got {actual_detach:?}"),
        );
    }
    if case.expect.stop_command.is_some() {
        let actual_stop = target.and_then(|candidate| candidate.stop_command.clone());
        push(
            "start.stop_command",
            actual_stop == case.expect.stop_command,
            format!(
                "expected {:?}, got {actual_stop:?}",
                case.expect.stop_command
            ),
        );
    }
}

fn compute_metrics(
    cases: &[CaseReport],
    start_cases: &[StartCaseReport],
    checks: &[Check],
) -> Metrics {
    let mut method_total = 0usize;
    let mut method_correct = 0usize;
    let mut predicted = 0usize;
    let mut unexpected = 0usize;
    let mut launch_total = 0usize;
    let mut launch_correct = 0usize;
    for case in cases {
        if let Some(expected) = &case.expect.methods {
            method_total += 1;
            let expected_set: BTreeSet<String> = expected.iter().cloned().collect();
            let actual_set: BTreeSet<String> = method_ids(&case.actual).into_iter().collect();
            if actual_set == expected_set {
                method_correct += 1;
            }
            for id in &actual_set {
                predicted += 1;
                if !expected_set.contains(id) {
                    unexpected += 1;
                }
            }
        }
        if let Some(expected) = &case.expect.launch {
            launch_total += 1;
            if case.actual.launch.as_deref() == Some(expected.as_str()) {
                launch_correct += 1;
            }
        }
    }
    let mut start_total = 0usize;
    let mut start_correct = 0usize;
    let mut health_total = 0usize;
    let mut health_correct = 0usize;
    for case in start_cases {
        let top = case.actual.first();
        let target = match &case.expect.command {
            Some(command) => case
                .actual
                .iter()
                .find(|candidate| &candidate.command == command),
            None => top,
        };
        if let Some(expected) = &case.expect.top_command {
            start_total += 1;
            if top.map(|candidate| &candidate.command) == Some(expected) {
                start_correct += 1;
            }
        } else if let Some(expected) = &case.expect.command {
            start_total += 1;
            if case
                .actual
                .iter()
                .any(|candidate| &candidate.command == expected)
            {
                start_correct += 1;
            }
        }
        if let Some(expected) = &case.expect.health {
            health_total += 1;
            if target.map(|candidate| candidate.health.as_str()) == Some(expected.as_str()) {
                health_correct += 1;
            }
        }
    }
    // Keep the `checks` parameter in the signature so callers cannot compute
    // metrics without running the assertion table.
    let _ = checks;
    Metrics {
        method_selection: Ratio::from_counts(method_total, method_correct),
        start_command: Ratio::from_counts(
            launch_total + start_total,
            launch_correct + start_correct,
        ),
        false_positive: FalsePositiveRate {
            predicted,
            unexpected,
            rate: if predicted == 0 {
                0.0
            } else {
                unexpected as f64 / predicted as f64
            },
        },
        health: Ratio::from_counts(health_total, health_correct),
    }
}

fn baseline_changes(previous: &Baseline, current: &Baseline) -> Vec<String> {
    let mut changes = Vec::new();
    if previous.metrics != current.metrics {
        changes.push(format!(
            "metrics: {:?} -> {:?}",
            previous.metrics, current.metrics
        ));
    }
    for (id, snapshot) in &current.cases {
        match previous.cases.get(id) {
            None => changes.push(format!("case {id}: added")),
            Some(old) if old != snapshot => {
                let mut fields = Vec::new();
                if old.methods != snapshot.methods {
                    fields.push("methods");
                }
                if old.launch != snapshot.launch {
                    fields.push("launch");
                }
                if old.category != snapshot.category {
                    fields.push("category");
                }
                if old.cli != snapshot.cli {
                    fields.push("cli");
                }
                if old.usable != snapshot.usable || old.supported != snapshot.supported {
                    fields.push("availability");
                }
                if old.warnings != snapshot.warnings {
                    fields.push("warnings");
                }
                if fields.is_empty() {
                    fields.push("snapshot");
                }
                changes.push(format!("case {id}: changed ({})", fields.join(", ")));
            }
            _ => {}
        }
    }
    for id in previous.cases.keys() {
        if !current.cases.contains_key(id) {
            changes.push(format!("case {id}: removed"));
        }
    }
    for (id, snapshot) in &current.start_cases {
        match previous.start_cases.get(id) {
            None => changes.push(format!("start case {id}: added")),
            Some(old) if old != snapshot => changes.push(format!("start case {id}: changed")),
            _ => {}
        }
    }
    for id in previous.start_cases.keys() {
        if !current.start_cases.contains_key(id) {
            changes.push(format!("start case {id}: removed"));
        }
    }
    changes
}

fn print_metrics(metrics: &Metrics) {
    println!(
        "method selection: {}/{} ({:.1}%)",
        metrics.method_selection.correct,
        metrics.method_selection.total,
        metrics.method_selection.accuracy * 100.0
    );
    println!(
        "start command: {}/{} ({:.1}%)",
        metrics.start_command.correct,
        metrics.start_command.total,
        metrics.start_command.accuracy * 100.0
    );
    println!(
        "method false positives: {}/{} ({:.1}%)",
        metrics.false_positive.unexpected,
        metrics.false_positive.predicted,
        metrics.false_positive.rate * 100.0
    );
    println!(
        "health: {}/{} ({:.1}%)",
        metrics.health.correct,
        metrics.health.total,
        metrics.health.accuracy * 100.0
    );
}

pub fn infer(opts: &InferOptions) -> Result<bool, String> {
    let manifest_path = opts.corpus.join("corpus.json");
    let text = fs::read_to_string(&manifest_path)
        .map_err(|err| format!("cannot read {}: {err}", manifest_path.display()))?;
    let corpus: Corpus = serde_json::from_str(&text)
        .map_err(|err| format!("invalid {}: {err}", manifest_path.display()))?;
    if corpus.cases.is_empty() && corpus.start_cases.is_empty() {
        return Err(format!("{} has no cases", manifest_path.display()));
    }

    let mut checks = Vec::new();
    let mut case_reports = Vec::new();
    let mut start_reports = Vec::new();
    let mut case_baseline = BTreeMap::new();
    let mut start_baseline = BTreeMap::new();

    for (index, case) in corpus.cases.iter().enumerate() {
        let fixture_dir = match &case.fixture {
            Some(path) => opts.corpus.join(path),
            None => opts.corpus.join("repos").join(&case.id),
        };
        let source = FixtureSource::from_dir(&fixture_dir).map_err(|err| {
            format!(
                "case {}: cannot load fixtures from {}: {err}",
                case.id,
                fixture_dir.display()
            )
        })?;
        artifact::set_source(Arc::new(source));
        let app_data = temp_dir("app", index);
        let _ = fs::remove_dir_all(&app_data);
        fs::create_dir_all(&app_data)
            .map_err(|err| format!("case {}: cannot create workspace: {err}", case.id))?;
        let url = format!("https://github.com/{}", case.repo);
        let preview = catalog::preview_recipe_for_platform(&app_data, &url, &case.platform, None)
            .map_err(|err| format!("case {}: preview failed: {err}", case.id))?;
        let _ = fs::remove_dir_all(&app_data);
        let snapshot = case_snapshot(&preview.recipe, &preview);
        check_case(case, &snapshot, &mut checks);
        case_baseline.insert(case.id.clone(), snapshot.clone());
        case_reports.push(CaseReport {
            id: case.id.clone(),
            repo: case.repo.clone(),
            platform: case.platform.clone(),
            dimensions: case.dimensions.clone(),
            expect: case.expect.clone(),
            actual: snapshot,
        });
    }
    artifact::reset_source();

    for (index, case) in corpus.start_cases.iter().enumerate() {
        let actual = run_start_case(&opts.corpus, case, index)?;
        check_start_case(case, &actual, &mut checks);
        start_baseline.insert(case.id.clone(), actual.clone());
        start_reports.push(StartCaseReport {
            id: case.id.clone(),
            app_name: case.app_name.clone(),
            expect: case.expect.clone(),
            actual,
        });
    }

    let metrics = compute_metrics(&case_reports, &start_reports, &checks);
    let current_baseline = Baseline {
        version: corpus.version,
        metrics: metrics.clone(),
        cases: case_baseline,
        start_cases: start_baseline,
    };

    let mut changes = Vec::new();
    if opts.update_baseline {
        let text = serde_json::to_string_pretty(&current_baseline)
            .map_err(|err| format!("cannot serialize baseline: {err}"))?;
        fs::write(&opts.baseline, format!("{text}\n"))
            .map_err(|err| format!("cannot write {}: {err}", opts.baseline.display()))?;
        println!("baseline updated: {}", opts.baseline.display());
    } else {
        let text = fs::read_to_string(&opts.baseline).map_err(|err| {
            format!(
                "cannot read baseline {}: {err}; run with --update-baseline",
                opts.baseline.display()
            )
        })?;
        let previous: Baseline = serde_json::from_str(&text)
            .map_err(|err| format!("invalid baseline {}: {err}", opts.baseline.display()))?;
        changes = baseline_changes(&previous, &current_baseline);
    }

    println!(
        "inference corpus: {} repo cases, {} start cases",
        corpus.cases.len(),
        corpus.start_cases.len()
    );
    print_metrics(&metrics);
    let failed: Vec<&Check> = checks.iter().filter(|check| !check.pass).collect();
    for check in &failed {
        println!("  FAIL {} {}: {}", check.case, check.name, check.detail);
    }
    for change in &changes {
        println!("  BASELINE {change}");
    }
    if !changes.is_empty() && !opts.update_baseline {
        println!(
            "baseline differs from {}; review the changes and re-run with --update-baseline",
            opts.baseline.display()
        );
    }

    if let Some(path) = &opts.report {
        let report = Report {
            version: corpus.version,
            metrics: metrics.clone(),
            checks: checks.clone(),
            baseline_changes: changes.clone(),
            cases: case_reports,
            start_cases: start_reports,
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let text = serde_json::to_string_pretty(&report)
            .map_err(|err| format!("cannot serialize report: {err}"))?;
        fs::write(path, format!("{text}\n"))
            .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    }

    let passed = failed.is_empty() && (changes.is_empty() || opts.update_baseline);
    Ok(passed)
}
