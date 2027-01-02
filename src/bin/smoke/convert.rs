//! `smoke convert`: authoring-time converter from package-manager metadata
//! (winget manifests, Homebrew formulae, Scoop bucket manifests) into EasyAI
//! recipes. Every converted recipe is gated by the schema linter and the
//! Phase 1 smoke driver before it is written to the catalog (ROADMAP Phase 3).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use easyai::catalog::{CliUsage, Method, Recipe, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::gate;

pub struct ConvertOptions {
    pub input: PathBuf,
    pub out: PathBuf,
    pub report: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConvertedEntry {
    pub id: String,
    pub sources: Vec<String>,
    pub methods: Vec<String>,
    pub platforms: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedEntry {
    pub id: String,
    pub source: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedEntry {
    pub source: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ConvertReport {
    pub converted: Vec<ConvertedEntry>,
    pub failed: Vec<FailedEntry>,
    pub skipped: Vec<SkippedEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Brew,
    Scoop,
    Winget,
}

impl SourceKind {
    fn as_str(self) -> &'static str {
        match self {
            SourceKind::Brew => "brew",
            SourceKind::Scoop => "scoop",
            SourceKind::Winget => "winget",
        }
    }
}

#[derive(Debug, Clone)]
struct InputUnit {
    kind: SourceKind,
    path: PathBuf,
}

#[derive(Debug, Clone)]
struct Converted {
    id: String,
    name: String,
    description: String,
    website: Option<String>,
    executable: Option<String>,
    source: SourceKind,
    methods: Vec<Method>,
}

#[derive(Debug, Default)]
struct Merged {
    id: String,
    name: String,
    description: String,
    website: Option<String>,
    executable: Option<String>,
    sources: Vec<String>,
    methods: Vec<Method>,
}

#[derive(Debug)]
enum ParseOutcome {
    Recipe(Converted),
    Skipped(String),
}

pub fn convert(opts: &ConvertOptions) -> Result<ConvertReport, String> {
    let mut report = ConvertReport::default();
    let units = discover_inputs(&opts.input)?;
    let mut merged: BTreeMap<String, Merged> = BTreeMap::new();
    let mut broken: HashSet<String> = HashSet::new();

    for unit in units {
        let source_label = format!("{}:{}", unit.kind.as_str(), unit.path.display());
        let outcome = match unit.kind {
            SourceKind::Brew => parse_brew_file(&unit.path),
            SourceKind::Scoop => parse_scoop_file(&unit.path),
            SourceKind::Winget => parse_winget_dir(&unit.path),
        };
        match outcome {
            Ok(ParseOutcome::Recipe(converted)) => {
                let id = converted.id.clone();
                let key = id_key(&id);
                if broken.contains(&key) {
                    continue;
                }
                match merged.get_mut(&key) {
                    Some(existing) => {
                        if let Err(err) = merge_into(existing, converted) {
                            let existing_id = existing.id.clone();
                            broken.insert(key.clone());
                            merged.remove(&key);
                            report.failed.push(FailedEntry {
                                id: existing_id,
                                source: source_label,
                                error: err,
                            });
                        }
                    }
                    None => {
                        let mut entry = Merged {
                            id: converted.id,
                            name: converted.name,
                            description: converted.description,
                            website: converted.website,
                            executable: converted.executable,
                            sources: Vec::new(),
                            methods: Vec::new(),
                        };
                        entry.sources.push(converted.source.as_str().to_string());
                        entry.methods.extend(converted.methods);
                        merged.insert(key, entry);
                    }
                }
            }
            Ok(ParseOutcome::Skipped(reason)) => report.skipped.push(SkippedEntry {
                source: source_label,
                reason,
            }),
            Err(err) => {
                let id = fallback_id(&unit.path);
                let key = id_key(&id);
                broken.insert(key.clone());
                merged.remove(&key);
                report.failed.push(FailedEntry {
                    id,
                    source: source_label,
                    error: err,
                });
            }
        }
    }

    let temp_root = std::env::temp_dir().join(format!(
        "easyai-convert-{}-{}",
        std::process::id(),
        now_nanos()
    ));
    fs::create_dir_all(&temp_root)
        .map_err(|err| format!("cannot create {}: {err}", temp_root.display()))?;
    fs::create_dir_all(&opts.out)
        .map_err(|err| format!("cannot create {}: {err}", opts.out.display()))?;

    for (_key, entry) in merged {
        let recipe = build_recipe(&entry)?;
        let id = recipe.id.clone();
        let candidate_dir = temp_root.join(&id);
        let gated = match gate::write_and_gate(&recipe, &candidate_dir, None) {
            Ok(gated) => gated,
            Err(err) => {
                report.failed.push(FailedEntry {
                    id,
                    source: entry.sources.join(","),
                    error: err,
                });
                let _ = fs::remove_dir_all(&candidate_dir);
                continue;
            }
        };

        let out_path = opts.out.join(format!("{id}.json"));
        let temp_out = opts.out.join(format!(".{id}.json.tmp"));
        fs::write(&temp_out, &gated.text)
            .map_err(|err| format!("cannot write {}: {err}", temp_out.display()))?;
        fs::rename(&temp_out, &out_path)
            .map_err(|err| format!("cannot write {}: {err}", out_path.display()))?;
        let _ = fs::remove_dir_all(&candidate_dir);
        report.converted.push(ConvertedEntry {
            id: recipe.id.clone(),
            sources: entry.sources,
            methods: recipe
                .methods
                .iter()
                .map(|method| method.id.clone())
                .collect(),
            platforms: recipe.platforms,
        });
    }
    let _ = fs::remove_dir_all(&temp_root);

    if let Some(path) = &opts.report {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
            }
        }
        let text = serde_json::to_string_pretty(&report).map_err(|err| err.to_string())?;
        fs::write(path, format!("{text}\n"))
            .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    }
    Ok(report)
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn fallback_id(path: &Path) -> String {
    let raw = if path.is_dir() {
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("unknown")
    } else {
        path.file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("unknown")
    };
    slug(raw)
}

fn discover_inputs(input: &Path) -> Result<Vec<InputUnit>, String> {
    if !input.exists() {
        return Err(format!("input path {} does not exist", input.display()));
    }
    let mut units = Vec::new();
    let mut winget_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    if input.is_file() {
        match input.extension().and_then(|ext| ext.to_str()) {
            Some("rb") => units.push(InputUnit {
                kind: SourceKind::Brew,
                path: input.to_path_buf(),
            }),
            Some("json") => units.push(InputUnit {
                kind: SourceKind::Scoop,
                path: input.to_path_buf(),
            }),
            Some("yaml") | Some("yml") => {
                let dir = input.parent().unwrap_or(input).to_path_buf();
                winget_dirs.insert(dir);
            }
            _ => {}
        }
    } else {
        collect_dir(input, &mut units, &mut winget_dirs)?;
    }
    for dir in winget_dirs {
        units.push(InputUnit {
            kind: SourceKind::Winget,
            path: dir,
        });
    }
    units.sort_by(|left, right| {
        left.kind
            .as_str()
            .cmp(right.kind.as_str())
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(units)
}

fn collect_dir(
    dir: &Path,
    units: &mut Vec<InputUnit>,
    winget_dirs: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|err| format!("cannot read {}: {err}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_dir(&path, units, winget_dirs)?;
            continue;
        }
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("rb") => units.push(InputUnit {
                kind: SourceKind::Brew,
                path,
            }),
            Some("json") => units.push(InputUnit {
                kind: SourceKind::Scoop,
                path,
            }),
            Some("yaml") | Some("yml") => {
                if let Some(parent) = path.parent() {
                    winget_dirs.insert(parent.to_path_buf());
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn merge_into(existing: &mut Merged, converted: Converted) -> Result<(), String> {
    if existing.name.trim().is_empty() && !converted.name.trim().is_empty() {
        existing.name = converted.name;
    }
    if existing.description.trim().is_empty() && !converted.description.trim().is_empty() {
        existing.description = converted.description;
    }
    if existing.website.is_none() {
        existing.website = converted.website;
    }
    if existing.executable.is_none() {
        existing.executable = converted.executable;
    }
    if !existing
        .sources
        .contains(&converted.source.as_str().to_string())
    {
        existing.sources.push(converted.source.as_str().to_string());
    }
    for method in converted.methods {
        if let Some(existing_method) = existing
            .methods
            .iter()
            .find(|candidate| candidate.id == method.id)
        {
            let same = match (&existing_method.package, &method.package) {
                (Some(left), Some(right)) => {
                    left.manager == right.manager && left.package == right.package
                }
                _ => false,
            };
            if same {
                continue;
            }
            return Err(format!(
                "conflicting method '{}' for recipe '{}'",
                method.id, existing.id
            ));
        }
        existing.methods.push(method);
    }
    Ok(())
}

fn build_recipe(entry: &Merged) -> Result<Recipe, String> {
    let mut methods = entry.methods.clone();
    methods.sort_by(|left, right| left.id.cmp(&right.id));
    let platforms = platforms_from_methods(&methods);
    let mut usage = Usage::default();
    if let Some(website) = entry
        .website
        .as_deref()
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
    {
        usage.website = Some(website.to_string());
    }
    if let Some(executable) = entry
        .executable
        .as_deref()
        .filter(|name| is_command_name(name))
    {
        usage.cli.push(CliUsage {
            id: None,
            label: format!("Run {executable}"),
            command: executable.to_string(),
            description: None,
        });
    }
    let usage = if usage.website.is_none() && usage.cli.is_empty() {
        None
    } else {
        Some(usage)
    };
    let glyph = entry
        .name
        .chars()
        .find(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_uppercase().to_string())
        .unwrap_or_default();
    Ok(Recipe {
        id: entry.id.clone(),
        name: entry.name.clone(),
        description: entry.description.clone(),
        glyph,
        color: palette_color(&entry.id),
        icon: String::new(),
        draft: false,
        platforms,
        category: None,
        methods,
        usage,
        default_method_id: None,
        legacy_install: None,
        legacy_service: None,
        legacy_uninstall: None,
        verification: None,
    })
}

fn palette_color(id: &str) -> String {
    const PALETTE: [&str; 6] = [
        "linear-gradient(135deg, #6366f1, #8b5cf6)",
        "linear-gradient(135deg, #0ea5e9, #2563eb)",
        "linear-gradient(135deg, #10b981, #0d9488)",
        "linear-gradient(135deg, #f59e0b, #ea580c)",
        "linear-gradient(135deg, #ec4899, #db2777)",
        "linear-gradient(135deg, #8b5cf6, #d946ef)",
    ];
    let hash = id.bytes().fold(0usize, |acc, byte| {
        acc.wrapping_mul(31).wrapping_add(byte as usize)
    });
    PALETTE[hash % PALETTE.len()].to_string()
}

fn platforms_from_methods(methods: &[Method]) -> Vec<String> {
    let mut platforms = BTreeSet::new();
    for method in methods {
        let oses: Vec<&str> = if method.when.os.is_empty() {
            vec!["linux", "macos", "windows"]
        } else {
            method.when.os.iter().map(String::as_str).collect()
        };
        let arches: Vec<&str> = if method.when.arch.is_empty() {
            vec!["x86_64", "aarch64"]
        } else {
            method.when.arch.iter().map(String::as_str).collect()
        };
        for os in &oses {
            for arch in &arches {
                if matches!(*os, "linux" | "macos" | "windows")
                    && matches!(*arch, "x86_64" | "aarch64")
                {
                    platforms.insert(format!("{os}-{arch}"));
                }
            }
        }
    }
    platforms.into_iter().collect()
}

fn package_method(
    id: &str,
    label: &str,
    manager: &str,
    package: &str,
    tap: Option<&str>,
    os: &[&str],
    arch: &[&str],
) -> Result<Method, String> {
    let value = serde_json::json!({
        "id": id,
        "kind": "package-manager",
        "label": label,
        "when": { "os": os, "arch": arch, "manager": [manager] },
        "prefer": 70,
        "package": {
            "manager": manager,
            "package": package,
            "tap": tap,
        },
        "version": { "type": "registry", "package": package },
        "uninstall": { "native": true },
    });
    serde_json::from_value(value).map_err(|err| format!("invalid generated method: {err}"))
}

// ---------------------------------------------------------------------------
// Homebrew formula (Ruby) parser

fn parse_brew_file(path: &Path) -> Result<ParseOutcome, String> {
    let text =
        fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    parse_brew_formula(path, &text)
}

fn parse_brew_formula(path: &Path, text: &str) -> Result<ParseOutcome, String> {
    if !text.contains("< Formula") {
        if text.contains("cask \"") || text.contains("cask '") {
            return Ok(ParseOutcome::Skipped(
                "Homebrew cask (desktop installer) is not converted".to_string(),
            ));
        }
        return Ok(ParseOutcome::Skipped("not a Homebrew formula".to_string()));
    }
    if text
        .lines()
        .any(|line| line.trim_start().starts_with("disable!"))
    {
        return Ok(ParseOutcome::Skipped(
            "Homebrew formula is disabled".to_string(),
        ));
    }
    let token = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| format!("{} has no file stem", path.display()))?;
    let id = slug(token);
    if id.is_empty() {
        return Err(format!("cannot derive recipe id from '{}'", token));
    }
    let class_name = text
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            let rest = trimmed.strip_prefix("class ")?;
            let (name, _) = rest.split_once("< Formula")?;
            Some(name.trim().to_string())
        })
        .unwrap_or_else(|| token.to_string());
    let name = humanize_identifier(&class_name);
    let description = directive_quoted(text, "desc").unwrap_or_default();
    let homepage = directive_quoted(text, "homepage");
    let executable = extract_brew_executable(text, token);
    let mut oses = vec!["linux", "macos"];
    if text.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("depends_on macos:") || line.starts_with("depends_on :macos")
    }) {
        oses = vec!["macos"];
    } else if text.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("depends_on linux:") || line.starts_with("depends_on :linux")
    }) {
        oses = vec!["linux"];
    }
    let mut arches = vec!["x86_64", "aarch64"];
    if text
        .lines()
        .any(|line| line.trim_start().starts_with("depends_on arch: :arm64"))
    {
        arches = vec!["aarch64"];
    } else if text
        .lines()
        .any(|line| line.trim_start().starts_with("depends_on arch: :x86_64"))
    {
        arches = vec!["x86_64"];
    }
    let method = package_method("brew", "Homebrew", "brew", token, None, &oses, &arches)?;
    Ok(ParseOutcome::Recipe(Converted {
        id,
        name,
        description,
        website: homepage,
        executable,
        source: SourceKind::Brew,
        methods: vec![method],
    }))
}

fn directive_quoted(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(key) else {
            continue;
        };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let rest = rest.trim_start();
        if let Some(value) = quoted_string(rest) {
            return Some(value);
        }
    }
    None
}

fn quoted_string(raw: &str) -> Option<String> {
    let mut chars = raw.chars();
    let quote = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut out = String::new();
    let mut escaped = false;
    for ch in chars {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' && quote == '"' {
            escaped = true;
        } else if ch == quote {
            return Some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

fn extract_brew_executable(text: &str, token: &str) -> Option<String> {
    let mut candidates = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.contains("bin.install") || trimmed.contains("bin.write_exec_script") {
            for value in all_quoted_strings(trimmed) {
                if let Some(name) = clean_command(&value) {
                    candidates.push(name);
                }
            }
        }
    }
    for pattern in ["#{bin}/", "bin/\""] {
        let mut rest = text;
        while let Some(index) = rest.find(pattern) {
            rest = &rest[index + pattern.len()..];
            let end = rest
                .find(|ch: char| {
                    ch.is_whitespace()
                        || matches!(ch, '"' | '\'' | '}' | ')' | ';' | '|' | '&' | ',')
                })
                .unwrap_or(rest.len());
            if let Some(name) = clean_command(&rest[..end]) {
                candidates.push(name);
            }
        }
    }
    if let Some(name) = clean_command(token) {
        candidates.push(name);
    }
    candidates.into_iter().next()
}

fn all_quoted_strings(line: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else {
            break;
        };
        values.push(after[..end].to_string());
        rest = &after[end + 1..];
    }
    values
}

// ---------------------------------------------------------------------------
// Scoop bucket manifest (JSON) parser

fn parse_scoop_file(path: &Path) -> Result<ParseOutcome, String> {
    let text =
        fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|err| format!("invalid JSON in {}: {err}", path.display()))?;
    let Some(object) = value.as_object() else {
        return Ok(ParseOutcome::Skipped(
            "not a Scoop manifest object".to_string(),
        ));
    };
    if !object.contains_key("version")
        && !object.contains_key("architecture")
        && !object.contains_key("checkver")
    {
        return Ok(ParseOutcome::Skipped(
            "JSON file does not look like a Scoop manifest".to_string(),
        ));
    }
    let version = object
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("Scoop manifest {} has no version", path.display()))?;
    let _ = version;
    let name_raw = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| format!("{} has no file stem", path.display()))?;
    let id = slug(name_raw);
    if id.is_empty() {
        return Err(format!("cannot derive recipe id from '{}'", name_raw));
    }
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let homepage = object
        .get("homepage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let mut arch = Vec::new();
    if let Some(architecture) = object.get("architecture").and_then(Value::as_object) {
        if architecture.contains_key("64bit") {
            arch.push("x86_64");
        }
        if architecture.contains_key("arm64") {
            arch.push("aarch64");
        }
    }
    if arch.is_empty() {
        arch.push("x86_64");
    }
    let mut bin_values = Vec::new();
    if let Some(value) = object.get("bin") {
        bin_values.push(value);
    }
    if let Some(architecture) = object.get("architecture").and_then(Value::as_object) {
        for arch in architecture.values() {
            if let Some(value) = arch.get("bin") {
                bin_values.push(value);
            }
        }
    }
    let executable = scoop_executable(&bin_values, name_raw);
    let bucket = scoop_bucket_from_path(path);
    let method = package_method(
        "scoop",
        "Scoop",
        "scoop",
        name_raw,
        bucket.as_deref(),
        &["windows"],
        &arch,
    )?;
    Ok(ParseOutcome::Recipe(Converted {
        id,
        name: humanize_identifier(name_raw),
        description,
        website: homepage,
        executable,
        source: SourceKind::Scoop,
        methods: vec![method],
    }))
}

fn scoop_bucket_from_path(path: &Path) -> Option<String> {
    for component in path.components() {
        if let std::path::Component::Normal(part) = component {
            let part = part.to_string_lossy();
            if part.eq_ignore_ascii_case("main") || part.eq_ignore_ascii_case("extras") {
                return Some(part.to_ascii_lowercase());
            }
        }
    }
    None
}

fn scoop_executable(values: &[&Value], preferred: &str) -> Option<String> {
    let preferred_key = id_key(preferred);
    let mut candidates = Vec::new();
    for value in values {
        collect_scoop_candidates(value, &mut candidates);
    }
    if let Some(matched) = candidates
        .iter()
        .find(|candidate| id_key(candidate) == preferred_key)
    {
        return Some(matched.clone());
    }
    let prefix = preferred_key.split('-').next().unwrap_or(&preferred_key);
    if !prefix.is_empty() {
        if let Some(matched) = candidates.iter().find(|candidate| {
            let key = id_key(candidate);
            key.starts_with(prefix) || prefix.starts_with(&key)
        }) {
            return Some(matched.clone());
        }
    }
    if let Some(matched) = candidates
        .iter()
        .find(|candidate| id_key(candidate).ends_with("cli"))
    {
        return Some(matched.clone());
    }
    candidates.into_iter().next()
}

fn collect_scoop_candidates(value: &Value, candidates: &mut Vec<String>) {
    match value {
        Value::String(raw) => candidates.extend(clean_command(raw)),
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(raw) => candidates.extend(clean_command(raw)),
                    Value::Array(parts) => {
                        let alias = parts.get(1).and_then(Value::as_str);
                        if let Some(name) = alias.and_then(clean_command) {
                            candidates.push(name);
                        } else if let Some(name) = parts
                            .first()
                            .and_then(Value::as_str)
                            .and_then(clean_command)
                        {
                            candidates.push(name);
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::Object(map) => {
            for key in map.keys() {
                candidates.extend(clean_command(key));
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// winget manifest (YAML) parser

fn parse_winget_dir(dir: &Path) -> Result<ParseOutcome, String> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|err| format!("cannot read {}: {err}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.is_file()
                && matches!(
                    path.extension().and_then(|ext| ext.to_str()),
                    Some("yaml") | Some("yml")
                )
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Ok(ParseOutcome::Skipped(
            "winget directory has no YAML manifests".to_string(),
        ));
    }
    let mut manifest = WingetManifest::default();
    let mut found_any = false;
    for file in &files {
        let text = fs::read_to_string(file)
            .map_err(|err| format!("cannot read {}: {err}", file.display()))?;
        if !text.contains("PackageIdentifier") {
            continue;
        }
        found_any = true;
        manifest.merge(&parse_winget_yaml(&text));
    }
    if !found_any {
        return Ok(ParseOutcome::Skipped(
            "YAML directory has no winget manifests".to_string(),
        ));
    }
    let package_id = manifest
        .package_id
        .clone()
        .ok_or_else(|| format!("winget manifest {} has no PackageIdentifier", dir.display()))?;
    let _version = manifest
        .version
        .clone()
        .ok_or_else(|| format!("winget manifest {} has no PackageVersion", dir.display()))?;
    let tail = package_id.rsplit('.').next().unwrap_or(&package_id);
    let id = slug(tail);
    if id.is_empty() {
        return Err(format!("cannot derive recipe id from '{package_id}'"));
    }
    let name = manifest
        .package_name
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| humanize_identifier(tail));
    let description = manifest.short_description.clone().unwrap_or_default();
    let website = manifest
        .package_url
        .clone()
        .or_else(|| manifest.publisher_url.clone());
    let mut arch = Vec::new();
    for raw in &manifest.architectures {
        let lower = raw.trim().to_ascii_lowercase();
        let mapped = match lower.as_str() {
            "x64" | "x86_64" | "amd64" => Some("x86_64"),
            "arm64" | "aarch64" => Some("aarch64"),
            _ => None,
        };
        if let Some(mapped) = mapped {
            if !arch.contains(&mapped) {
                arch.push(mapped);
            }
        }
    }
    if arch.is_empty() {
        arch.push("x86_64");
    }
    let executable = manifest
        .commands
        .iter()
        .find_map(|command| clean_command(command));
    let method = package_method(
        "winget",
        "WinGet",
        "winget",
        &package_id,
        None,
        &["windows"],
        &arch,
    )?;
    Ok(ParseOutcome::Recipe(Converted {
        id,
        name,
        description,
        website,
        executable,
        source: SourceKind::Winget,
        methods: vec![method],
    }))
}

#[derive(Debug, Default)]
struct WingetManifest {
    package_id: Option<String>,
    version: Option<String>,
    package_name: Option<String>,
    short_description: Option<String>,
    package_url: Option<String>,
    publisher_url: Option<String>,
    commands: Vec<String>,
    architectures: Vec<String>,
}

impl WingetManifest {
    fn merge(&mut self, other: &WingetManifest) {
        if self.package_id.is_none() {
            self.package_id = other.package_id.clone();
        }
        if self.version.is_none() {
            self.version = other.version.clone();
        }
        if self.package_name.is_none() {
            self.package_name = other.package_name.clone();
        }
        if self.short_description.is_none() {
            self.short_description = other.short_description.clone();
        }
        if self.package_url.is_none() {
            self.package_url = other.package_url.clone();
        }
        if self.publisher_url.is_none() {
            self.publisher_url = other.publisher_url.clone();
        }
        for command in &other.commands {
            if !self.commands.contains(command) {
                self.commands.push(command.clone());
            }
        }
        for arch in &other.architectures {
            if !self.architectures.contains(arch) {
                self.architectures.push(arch.clone());
            }
        }
    }
}

fn parse_winget_yaml(text: &str) -> WingetManifest {
    let mut manifest = WingetManifest::default();
    let lines: Vec<&str> = text.lines().collect();
    let mut current_top: Option<String> = None;
    let mut skip_block = false;
    let mut current_installer_arch: Option<String> = None;
    let mut index = 0;
    while index < lines.len() {
        let raw = lines[index].trim_end_matches('\r');
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            index += 1;
            continue;
        }
        let indent = raw.len() - raw.trim_start_matches(' ').len();
        if skip_block {
            if indent > 0 || trimmed.starts_with("- ") {
                index += 1;
                continue;
            }
            skip_block = false;
        }
        if indent == 0 {
            if let Some(item) = trimmed.strip_prefix("- ") {
                match current_top.as_deref() {
                    Some("Commands") => {
                        if let Some(value) = scalar_value(item) {
                            manifest.commands.push(value);
                        }
                    }
                    Some("Installers") => {
                        current_installer_arch = None;
                        if let Some((key, value)) = split_key_value(item) {
                            if key == "Architecture" {
                                if let Some(value) = scalar_value(value) {
                                    manifest.architectures.push(value.clone());
                                    current_installer_arch = Some(value);
                                }
                            }
                        }
                    }
                    _ => {}
                }
                index += 1;
                continue;
            }
            if let Some((key, value)) = split_key_value(trimmed) {
                current_top = Some(key.to_string());
                current_installer_arch = None;
                if key == "Installers" {
                    index += 1;
                    continue;
                }
                let value_trimmed = value.trim();
                if value_trimmed.starts_with('|') || value_trimmed.starts_with('>') {
                    skip_block = true;
                    index += 1;
                    continue;
                }
                match key {
                    "PackageIdentifier" => set_if_empty(&mut manifest.package_id, value_trimmed),
                    "PackageVersion" => set_if_empty(&mut manifest.version, value_trimmed),
                    "PackageName" => set_if_empty(&mut manifest.package_name, value_trimmed),
                    "ShortDescription" => {
                        set_if_empty(&mut manifest.short_description, value_trimmed)
                    }
                    "PackageUrl" => set_if_empty(&mut manifest.package_url, value_trimmed),
                    "PublisherUrl" => set_if_empty(&mut manifest.publisher_url, value_trimmed),
                    "Commands"
                        if value_trimmed.starts_with('[') && value_trimmed.ends_with(']') =>
                    {
                        for item in value_trimmed[1..value_trimmed.len() - 1].split(',') {
                            if let Some(value) = scalar_value(item) {
                                manifest.commands.push(value);
                            }
                        }
                    }
                    _ => {}
                }
            }
            index += 1;
            continue;
        }
        if current_top.as_deref() == Some("Installers") && indent == 2 && !trimmed.starts_with('-')
        {
            if let Some((key, value)) = split_key_value(trimmed) {
                if key == "Architecture" {
                    if let Some(value) = scalar_value(value) {
                        if !manifest.architectures.contains(&value) {
                            manifest.architectures.push(value.clone());
                        }
                        current_installer_arch = Some(value);
                    }
                }
            }
        }
        index += 1;
    }
    let _ = current_installer_arch;
    manifest
}

fn set_if_empty(slot: &mut Option<String>, value: &str) {
    if slot.is_none() {
        if let Some(value) = scalar_value(value) {
            if !value.is_empty() {
                *slot = Some(value);
            }
        }
    }
}

fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(':')?;
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    Some((key, value.trim_start()))
}

fn scalar_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value = if let Some(inner) = quoted_string(trimmed) {
        inner
    } else {
        // Strip an unquoted trailing comment separated by whitespace.
        let without_comment = trimmed
            .find(" #")
            .map(|index| &trimmed[..index])
            .unwrap_or(trimmed);
        without_comment.trim().to_string()
    };
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

// ---------------------------------------------------------------------------
// Shared helpers

fn id_key(id: &str) -> String {
    id.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

fn slug(value: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn humanize_identifier(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();
    for (index, ch) in chars.iter().copied().enumerate() {
        if matches!(ch, '-' | '_' | '.' | ' ') {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        if ch.is_uppercase() && !current.is_empty() {
            let prev = chars[index - 1];
            let next_lower = chars.get(index + 1).is_some_and(|next| next.is_lowercase());
            if prev.is_lowercase() || prev.is_ascii_digit() || (prev.is_uppercase() && next_lower) {
                words.push(std::mem::take(&mut current));
            }
        }
        current.push(ch);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
        .into_iter()
        .map(|word| {
            let mut chars = word.chars();
            let Some(first) = chars.next() else {
                return String::new();
            };
            let mut out = String::new();
            out.push(first.to_ascii_uppercase());
            out.extend(chars.map(|ch| ch.to_ascii_lowercase()));
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_command_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with('-')
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

fn clean_command(raw: &str) -> Option<String> {
    let first = raw.split_whitespace().next()?;
    let base = first.rsplit(['/', '\\']).next().unwrap_or(first);
    let base = base.trim_matches('"').trim_matches('\'');
    let base = ["exe", "cmd", "bat"]
        .iter()
        .find_map(|ext| {
            let suffix = format!(".{ext}");
            base.strip_suffix(&suffix).filter(|stem| !stem.is_empty())
        })
        .unwrap_or(base);
    if is_command_name(base) {
        Some(base.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{self, DriveOptions};
    use easyai::catalog::MethodKind;

    #[test]
    fn converts_brew_formula() {
        let text = r##"
class LlamaCpp < Formula
  desc "LLM inference in C/C++"
  homepage "https://llama.app"
  def install
    system "cmake", "--install", "build"
  end
  test do
    assert_match "Available commands", shell_output("#{bin}/llama 2>&1")
  end
end
"##;
        let outcome = parse_brew_formula(Path::new("llama.cpp.rb"), text).unwrap();
        let ParseOutcome::Recipe(recipe) = outcome else {
            panic!("expected recipe");
        };
        assert_eq!(recipe.id, "llama-cpp");
        assert_eq!(recipe.name, "Llama Cpp");
        assert_eq!(recipe.executable.as_deref(), Some("llama"));
        let method = &recipe.methods[0];
        assert_eq!(method.kind, MethodKind::PackageManager);
        let package = method.package.as_ref().unwrap();
        assert_eq!(package.manager, "brew");
        assert_eq!(package.package, "llama.cpp");
        assert_eq!(
            method.version.as_ref().map(|version| version.kind.as_str()),
            Some("registry")
        );
        assert!(method.uninstall.as_ref().unwrap().native);
    }

    #[test]
    fn skips_disabled_and_cask_brew_files() {
        let disabled =
            "class Mods < Formula\n  disable! date: \"2027-01-17\", because: :repo_archived\nend\n";
        assert!(matches!(
            parse_brew_formula(Path::new("mods.rb"), disabled).unwrap(),
            ParseOutcome::Skipped(_)
        ));
        let cask = "cask \"jan\" do\n  version \"0.8.8\"\nend\n";
        assert!(matches!(
            parse_brew_formula(Path::new("jan.rb"), cask).unwrap(),
            ParseOutcome::Skipped(_)
        ));
    }

    #[test]
    fn converts_scoop_manifest() {
        let value = serde_json::json!({
            "version": "1.2.3",
            "description": "AI command line tool",
            "homepage": "https://example.com",
            "architecture": {
                "64bit": { "url": "https://example.com/x.zip", "hash": "abc" },
                "arm64": { "url": "https://example.com/y.zip", "hash": "def" }
            },
            "bin": [["bin\\tool.exe", "tool"]]
        });
        let path = Path::new("scoop/main/tool.json");
        let text = value.to_string();
        let outcome = parse_scoop_value(path, &text).unwrap();
        let ParseOutcome::Recipe(recipe) = outcome else {
            panic!("expected recipe");
        };
        assert_eq!(recipe.id, "tool");
        assert_eq!(recipe.executable.as_deref(), Some("tool"));
        let method = &recipe.methods[0];
        let package = method.package.as_ref().unwrap();
        assert_eq!(package.manager, "scoop");
        assert_eq!(package.package, "tool");
        assert_eq!(package.tap.as_deref(), Some("main"));
        assert_eq!(method.when.arch, vec!["x86_64", "aarch64"]);
        assert_eq!(method.when.os, vec!["windows"]);
    }

    fn parse_scoop_value(path: &Path, text: &str) -> Result<ParseOutcome, String> {
        // Reuse the parser by writing a temporary file.
        let dir =
            std::env::temp_dir().join(format!("easyai-convert-scoop-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, text).unwrap();
        let outcome = parse_scoop_file(&target);
        let _ = fs::remove_dir_all(&dir);
        outcome
    }

    #[test]
    fn converts_winget_manifest_directory() {
        let dir =
            std::env::temp_dir().join(format!("easyai-convert-winget-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("Publisher.Tool.yaml"),
            "PackageIdentifier: Publisher.Tool\nPackageVersion: 1.2.3\nManifestType: version\n",
        )
        .unwrap();
        fs::write(
            dir.join("Publisher.Tool.installer.yaml"),
            "PackageIdentifier: Publisher.Tool\nPackageVersion: 1.2.3\nCommands:\n- tool\nInstallers:\n- Architecture: x64\n  InstallerType: zip\n- Architecture: arm64\n  InstallerType: zip\n",
        )
        .unwrap();
        fs::write(
            dir.join("Publisher.Tool.locale.en-US.yaml"),
            "PackageIdentifier: Publisher.Tool\nPackageVersion: 1.2.3\nPackageName: Tool\nShortDescription: An AI tool\nPackageUrl: https://example.com/tool\n",
        )
        .unwrap();
        let outcome = parse_winget_dir(&dir).unwrap();
        let ParseOutcome::Recipe(recipe) = outcome else {
            panic!("expected recipe");
        };
        assert_eq!(recipe.id, "tool");
        assert_eq!(recipe.name, "Tool");
        assert_eq!(recipe.description, "An AI tool");
        assert_eq!(recipe.executable.as_deref(), Some("tool"));
        let method = &recipe.methods[0];
        let package = method.package.as_ref().unwrap();
        assert_eq!(package.manager, "winget");
        assert_eq!(package.package, "Publisher.Tool");
        assert_eq!(method.when.arch, vec!["x86_64", "aarch64"]);
        assert_eq!(
            method.version.as_ref().and_then(|v| v.package.as_deref()),
            Some("Publisher.Tool")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gate_rejects_recipe_that_passes_lint_but_fails_smoke() {
        let root =
            std::env::temp_dir().join(format!("easyai-convert-gate-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let recipe = Recipe {
            id: "broken".to_string(),
            name: "Broken".to_string(),
            description: String::new(),
            glyph: "B".to_string(),
            color: String::new(),
            icon: String::new(),
            draft: false,
            platforms: vec!["linux-x86_64".to_string()],
            category: None,
            methods: vec![serde_json::from_value(serde_json::json!({
                "id": "unknown",
                "kind": "package-manager",
                "when": { "os": ["linux"], "arch": ["x86_64"], "manager": ["not-a-manager"] },
                "package": { "manager": "not-a-manager", "package": "demo" },
                "version": { "type": "registry", "package": "demo" },
                "uninstall": { "native": true }
            }))
            .unwrap()],
            usage: None,
            default_method_id: None,
            legacy_install: None,
            legacy_service: None,
            legacy_uninstall: None,
            verification: None,
        };
        recipe.validate().unwrap();
        let path = root.join("broken.json");
        fs::write(&path, serde_json::to_string_pretty(&recipe).unwrap()).unwrap();
        let result = drive::drive(&DriveOptions {
            recipe_path: path,
            method_id: Some("unknown".to_string()),
            result_dir: root.join("result"),
            image: "host".to_string(),
            mode: "pinned".to_string(),
            fixtures: None,
            injection: None,
        });
        assert_eq!(result.verdict, "fail", "{:#?}", result);
        let _ = fs::remove_dir_all(&root);
    }
}
