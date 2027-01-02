use std::cmp::Ordering;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::catalog::{self, Method, MethodKind};
use crate::db;
use crate::events::EventSink;
use crate::github;

/// How long to wait between automatic background checks. GitHub's
/// unauthenticated API allows 60 requests per hour, so a daily sweep is safe
/// even with a few dozen installed applications.
pub const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// Upper bound on repositories contacted in a single sweep, so a large catalog
/// cannot exhaust the API quota.
const MAX_CHECKS_PER_RUN: usize = 20;

const LAST_CHECK_KEY: &str = "update_checked_at";
const CACHE_PREFIX: &str = "update:";

/// The result of comparing the installed version against the newest published
/// one. Cached in the settings table so the UI can show it without a request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub app_id: String,
    pub installed_version: String,
    pub latest_version: String,
    pub available: bool,
    /// Where the latest version came from, e.g. `github-release`.
    pub source: String,
    /// Epoch seconds of the check that produced this record.
    pub checked_at: String,
}

/// Emitted only when a newer version is actually found, so the UI is not
/// redrawn on every sweep.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateEvent {
    pub app_id: String,
    pub installed_version: String,
    pub latest_version: String,
}

/// Compares two version strings, newest last.
///
/// Both sides are split into runs of digits and letters, so `1.10` sorts after
/// `1.9` and `1.2` equals `1.2.0`. A pre-release suffix (`1.0.0-beta`) sorts
/// before the plain release (`1.0.0`).
pub fn compare_versions(left: &str, right: &str) -> Ordering {
    let left = tokenize(left);
    let right = tokenize(right);
    let width = left.len().max(right.len());
    for index in 0..width {
        let ordering = match (left.get(index), right.get(index)) {
            (Some(Token::Num(a)), Some(Token::Num(b))) => a.cmp(b),
            (Some(Token::Num(a)), None) => a.cmp(&0),
            (None, Some(Token::Num(b))) => 0u64.cmp(b),
            (Some(Token::Text(a)), Some(Token::Text(b))) => a.cmp(b),
            // A trailing pre-release marker sorts before the bare release.
            (Some(Token::Text(_)), None) => Ordering::Less,
            (None, Some(Token::Text(_))) => Ordering::Greater,
            // Numbers sort before text at the same position.
            (Some(Token::Num(_)), Some(Token::Text(_))) => Ordering::Less,
            (Some(Token::Text(_)), Some(Token::Num(_))) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Num(u64),
    Text(String),
}

fn tokenize(value: &str) -> Vec<Token> {
    let value = normalize_tag(value);
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut numeric = false;
    for ch in value.chars() {
        if !ch.is_ascii_alphanumeric() {
            flush(&mut tokens, &mut current, numeric);
            continue;
        }
        let is_numeric = ch.is_ascii_digit();
        if !current.is_empty() && is_numeric != numeric {
            flush(&mut tokens, &mut current, numeric);
        }
        numeric = is_numeric;
        current.push(ch);
    }
    flush(&mut tokens, &mut current, numeric);
    tokens
}

fn flush(tokens: &mut Vec<Token>, current: &mut String, numeric: bool) {
    if current.is_empty() {
        return;
    }
    if numeric {
        tokens.push(Token::Num(current.parse().unwrap_or(u64::MAX)));
    } else {
        tokens.push(Token::Text(current.to_ascii_lowercase()));
    }
    current.clear();
}

/// Drops the `v` prefix GitHub tags usually carry.
fn normalize_tag(tag: &str) -> String {
    tag.trim().trim_start_matches(['v', 'V']).trim().to_string()
}

struct Latest {
    version: String,
    source: String,
}

/// Newest version published for the installed method.
///
/// Only `github-release` sources are resolved; other kinds return an
/// explanatory error instead of silently reporting "up to date".
fn latest_version(method: &Method) -> Result<Latest, String> {
    let default_kind = if method.kind == MethodKind::Container {
        "image"
    } else {
        "github-release"
    };
    let kind = method
        .version
        .as_ref()
        .map(|source| source.kind.as_str())
        .unwrap_or(default_kind);
    match kind {
        "npm" => return latest_npm(method),
        "registry" => return latest_registry(method),
        "image" => return latest_image(method),
        "github-release" => {}
        _ => {
            return Err(format!(
                "Checking updates for the '{kind}' version source is not supported yet."
            ));
        }
    }
    let repo = method
        .version
        .as_ref()
        .and_then(|source| source.repo.clone())
        .or_else(|| {
            method
                .source
                .as_ref()
                .and_then(|source| source.repo.clone())
        })
        .ok_or_else(|| "The install method has no repository to check.".to_string())?;
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| format!("'{repo}' is not a valid GitHub repository."))?;
    let release = github::latest_release(owner, name)?
        .ok_or_else(|| format!("{repo} has not published a release."))?;
    Ok(Latest {
        version: normalize_tag(&release.tag_name),
        source: "github-release".to_string(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImageReference {
    registry: String,
    repository: String,
    reference: String,
}

impl ImageReference {
    fn registry_host(&self) -> &str {
        if self.registry == "docker.io" {
            "registry-1.docker.io"
        } else {
            &self.registry
        }
    }
}

/// Splits a container image reference into registry, repository and tag or
/// digest. Unqualified names default to Docker Hub with an implicit `latest`
/// tag, matching `docker pull` behaviour.
fn parse_image_reference(
    image: &str,
    tag: Option<&str>,
    digest: Option<&str>,
) -> Result<ImageReference, String> {
    let image = image.trim();
    if image.is_empty() {
        return Err("The container update source has no image name.".to_string());
    }
    let (without_digest, embedded_digest) = match image.split_once('@') {
        Some((name, value)) => (name, Some(value.trim().to_string())),
        None => (image, None),
    };
    let last_slash = without_digest.rfind('/');
    let (name_part, embedded_tag) = match without_digest.rfind(':') {
        Some(index) if last_slash.map_or(true, |slash| index > slash) => (
            &without_digest[..index],
            Some(without_digest[index + 1..].to_string()),
        ),
        _ => (without_digest, None),
    };
    if name_part.is_empty() {
        return Err(format!(
            "'{image}' is not a valid container image reference."
        ));
    }
    let (registry, repository) = match name_part.split_once('/') {
        Some((first, rest))
            if first.contains('.') || first.contains(':') || first == "localhost" =>
        {
            (first.to_string(), rest.to_string())
        }
        Some(_) => ("docker.io".to_string(), name_part.to_string()),
        None => ("docker.io".to_string(), format!("library/{name_part}")),
    };
    if repository.is_empty() {
        return Err(format!("'{image}' has no repository name."));
    }
    let reference = digest
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or(embedded_digest)
        .or_else(|| {
            tag.map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .or(embedded_tag)
        .unwrap_or_else(|| "latest".to_string());
    Ok(ImageReference {
        registry,
        repository,
        reference,
    })
}

fn latest_image(method: &Method) -> Result<Latest, String> {
    let image = method
        .image
        .as_ref()
        .ok_or_else(|| "The container method has no image to check for updates.".to_string())?;
    let image_name = method
        .version
        .as_ref()
        .and_then(|source| source.image.as_deref())
        .unwrap_or(&image.image);
    let parsed = parse_image_reference(image_name, image.tag.as_deref(), image.digest.as_deref())?;
    if parsed.reference.starts_with("sha256:") {
        return Ok(Latest {
            version: parsed.reference,
            source: "image".to_string(),
        });
    }
    let digest = fetch_registry_digest(&parsed, &|url, headers| {
        crate::artifact::fetch(url, headers)
    })?;
    Ok(Latest {
        version: digest,
        source: "image".to_string(),
    })
}

fn fetch_registry_digest<F>(reference: &ImageReference, fetch: &F) -> Result<String, String>
where
    F: Fn(&str, &[(&str, &str)]) -> Result<crate::artifact::Fetched, String>,
{
    const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
    let url = format!(
        "https://{}/v2/{}/manifests/{}",
        reference.registry_host(),
        reference.repository,
        reference.reference
    );
    let mut response = fetch(&url, &[("Accept", ACCEPT)])?;
    if response.status == 401 && reference.registry_host() == "registry-1.docker.io" {
        let token = fetch_docker_token(reference, fetch)?;
        let authorization = format!("Bearer {token}");
        response = fetch(
            &url,
            &[
                ("Accept", ACCEPT),
                ("Authorization", authorization.as_str()),
            ],
        )?;
    }
    if !response.is_success() {
        return Err(format!(
            "Container registry returned {} for {}:{}.",
            response.status, reference.repository, reference.reference
        ));
    }
    if response.body.is_empty() {
        return Err(format!(
            "Container registry returned an empty manifest for {}:{}.",
            reference.repository, reference.reference
        ));
    }
    let mut hasher = Sha256::new();
    hasher.update(&response.body);
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(format!("sha256:{hex}"))
}

fn fetch_docker_token<F>(reference: &ImageReference, fetch: &F) -> Result<String, String>
where
    F: Fn(&str, &[(&str, &str)]) -> Result<crate::artifact::Fetched, String>,
{
    let url = format!(
        "https://auth.docker.io/token?service=registry.docker.io&scope=repository:{}:pull",
        reference.repository
    );
    let response = fetch(&url, &[])?;
    if !response.is_success() {
        return Err(format!(
            "Docker registry authentication failed with {} for {}.",
            response.status, reference.repository
        ));
    }
    let json: serde_json::Value = response
        .json()
        .map_err(|err| format!("Invalid Docker registry token response: {err}"))?;
    json.get("token")
        .or_else(|| json.get("access_token"))
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "Docker registry token response has no token.".to_string())
}

fn latest_npm(method: &Method) -> Result<Latest, String> {
    let package = method
        .version
        .as_ref()
        .and_then(|source| source.package.clone())
        .or_else(|| {
            method
                .language
                .as_ref()
                .map(|language| language.package.clone())
        })
        .ok_or_else(|| "The npm update source has no package name.".to_string())?;
    let response =
        crate::artifact::fetch(&format!("https://registry.npmjs.org/{package}/latest"), &[])
            .map_err(|err| format!("Could not reach the npm registry: {err}"))?;
    if !response.is_success() {
        return Err(format!(
            "npm registry returned {} for {package}.",
            response.status
        ));
    }
    let json: serde_json::Value = response
        .json()
        .map_err(|err| format!("Invalid npm registry response: {err}"))?;
    let version = json
        .get("version")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("npm registry response for {package} has no version."))?;
    Ok(Latest {
        version: version.to_string(),
        source: "npm".to_string(),
    })
}

fn latest_registry(method: &Method) -> Result<Latest, String> {
    let package = method
        .package
        .as_ref()
        .map(|package| package.package.clone())
        .or_else(|| {
            method
                .version
                .as_ref()
                .and_then(|source| source.package.clone())
        })
        .ok_or_else(|| "The registry update source has no package name.".to_string())?;
    let manager = method
        .package
        .as_ref()
        .map(|package| package.manager.as_str())
        .unwrap_or("brew");
    let (program, args) = registry_command(manager, &package)?;
    let output = Command::new(program)
        .args(&args)
        .output()
        .map_err(|err| crate::methods::command_error(program, &err))?;
    if !output.status.success() {
        let mut command = vec![program.to_string()];
        command.extend(args.iter().map(|arg| (*arg).to_string()));
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(crate::methods::command_failure_message(
            &command,
            &output.status,
            &stderr,
        ));
    }
    let version = if manager == "brew" {
        let json: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|err| format!("Invalid brew info output: {err}"))?;
        brew_stable_version(&json)
            .ok_or_else(|| format!("brew info for {package} has no stable version."))?
    } else {
        let text = String::from_utf8_lossy(&output.stdout);
        let field = if matches!(manager, "apt" | "apt-get") {
            "Candidate"
        } else {
            "Version"
        };
        registry_field_version(&text, field)
            .ok_or_else(|| format!("{manager} info for {package} has no {field}."))?
    };
    Ok(Latest {
        version,
        source: "registry".to_string(),
    })
}

fn registry_command<'a>(
    manager: &str,
    package: &'a str,
) -> Result<(&'static str, Vec<&'a str>), String> {
    let command = match manager {
        "brew" => ("brew", vec!["info", "--json=v2", package]),
        "apt" | "apt-get" => ("apt-cache", vec!["policy", package]),
        "dnf" | "rpm" => ("dnf", vec!["info", "--available", package]),
        "pacman" => ("pacman", vec!["-Si", package]),
        "zypper" => ("zypper", vec!["info", package]),
        "winget" => (
            "winget",
            vec![
                "show",
                "--id",
                package,
                "--exact",
                "--accept-source-agreements",
            ],
        ),
        "scoop" => ("scoop", vec!["info", package]),
        other => {
            return Err(format!(
                "Checking registry updates for the '{other}' manager is not supported yet."
            ));
        }
    };
    Ok(command)
}

fn registry_field_version(text: &str, field: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(field)
            .then(|| value.trim().to_string())
    })
}

fn brew_stable_version(json: &serde_json::Value) -> Option<String> {
    json.get("formulae")
        .and_then(serde_json::Value::as_array)
        .and_then(|formulae| formulae.first())
        .and_then(|formula| formula.get("versions"))
        .and_then(|versions| versions.get("stable"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            json.get("casks")
                .and_then(serde_json::Value::as_array)
                .and_then(|casks| casks.first())
                .and_then(|cask| cask.get("version"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
}

/// Checks one installed application and caches the outcome.
pub fn check(db_path: &Path, app_data: &Path, app_id: &str) -> Result<UpdateStatus, String> {
    let recipe = catalog::find(app_data, app_id)?.recipe;
    let record = db::get_installed(db_path, app_id)
        .map_err(|err| format!("Failed to load application state: {err}"))?
        .ok_or_else(|| "The application is not installed.".to_string())?;
    let method = crate::lifecycle::method_for(&recipe, &record)
        .ok_or_else(|| "The installed method is no longer present in the recipe.".to_string())?;

    let latest = latest_version(method)?;
    let available = update_available(method.kind, &record.version, &latest)?;
    let status = UpdateStatus {
        app_id: record.app_id.clone(),
        installed_version: record.version.clone(),
        latest_version: latest.version,
        available,
        source: latest.source,
        checked_at: now(),
    };
    store(db_path, &status);
    Ok(status)
}

fn update_available(kind: MethodKind, installed: &str, latest: &Latest) -> Result<bool, String> {
    if kind == MethodKind::Container && latest.source == "image" {
        if !installed.starts_with("sha256:") {
            return Err(format!(
                "The installed version '{installed}' is an image reference rather than a digest. Reinstall the container method to enable image update checks."
            ));
        }
        return Ok(installed != latest.version);
    }
    Ok(compare_versions(installed, &latest.version) == Ordering::Less)
}

/// The last known result for an application, without any network access.
pub fn cached(db_path: &Path, app_id: &str) -> Option<UpdateStatus> {
    db::get_setting(db_path, &format!("{CACHE_PREFIX}{app_id}"))
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok())
}

/// Checks every installed application, emitting an event for each one that has
/// a newer version. Failures are skipped: one unreachable repository must not
/// stop the sweep.
pub fn check_all(sink: &dyn EventSink, db_path: &Path, app_data: &Path) -> Vec<UpdateStatus> {
    let records = db::list_installed(db_path).unwrap_or_default();
    let mut statuses = Vec::new();
    for record in records.into_iter().take(MAX_CHECKS_PER_RUN) {
        let status = match check(db_path, app_data, &record.app_id) {
            Ok(status) => status,
            Err(err) => {
                log::warn!("Update check failed for '{}': {err}", record.app_id);
                continue;
            }
        };
        if status.available {
            emit(sink, &status);
        }
        statuses.push(status);
    }
    mark_checked(db_path);
    statuses
}

/// Whether the last full sweep is older than the check interval.
pub fn due(db_path: &Path) -> bool {
    let last = db::get_setting(db_path, LAST_CHECK_KEY)
        .ok()
        .flatten()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    now_secs().saturating_sub(last) >= CHECK_INTERVAL_SECS
}

fn mark_checked(db_path: &Path) {
    if let Err(err) = db::set_setting(db_path, LAST_CHECK_KEY, &now()) {
        log::warn!("Failed to record the update check time: {err}");
    }
}

fn store(db_path: &Path, status: &UpdateStatus) {
    let json = match serde_json::to_string(status) {
        Ok(json) => json,
        Err(err) => {
            log::warn!("Failed to serialize the update status: {err}");
            return;
        }
    };
    if let Err(err) = db::set_setting(db_path, &format!("{CACHE_PREFIX}{}", status.app_id), &json) {
        log::warn!("Failed to cache the update status: {err}");
    }
}

fn emit(sink: &dyn EventSink, status: &UpdateStatus) {
    sink.emit(
        "app-update-available",
        serde_json::to_value(UpdateEvent {
            app_id: status.app_id.clone(),
            installed_version: status.installed_version.clone(),
            latest_version: status.latest_version.clone(),
        })
        .unwrap_or(serde_json::Value::Null),
    );
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn now() -> String {
    now_secs().to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        brew_stable_version, compare_versions, fetch_registry_digest, normalize_tag,
        parse_image_reference, registry_command, registry_field_version, tokenize,
        update_available, ImageReference, Latest, Token,
    };
    use crate::catalog::MethodKind;
    use sha2::{Digest, Sha256};
    use std::cell::RefCell;
    use std::cmp::Ordering;

    #[test]
    fn reads_brew_formula_and_cask_versions() {
        let formula = serde_json::json!({
            "formulae": [{ "versions": { "stable": "1.2.3" } }]
        });
        assert_eq!(brew_stable_version(&formula).as_deref(), Some("1.2.3"));
        let cask = serde_json::json!({
            "casks": [{ "version": "4.5.6" }]
        });
        assert_eq!(brew_stable_version(&cask).as_deref(), Some("4.5.6"));
    }

    #[test]
    fn maps_registry_managers_to_version_commands() {
        let (program, args) = registry_command("brew", "llama.cpp").unwrap();
        assert_eq!(program, "brew");
        assert_eq!(args, vec!["info", "--json=v2", "llama.cpp"]);
        let (program, args) = registry_command("winget", "Anthropic.Claude").unwrap();
        assert_eq!(program, "winget");
        assert_eq!(
            args,
            vec![
                "show",
                "--id",
                "Anthropic.Claude",
                "--exact",
                "--accept-source-agreements"
            ]
        );
        let (program, args) = registry_command("scoop", "aichat").unwrap();
        assert_eq!(program, "scoop");
        assert_eq!(args, vec!["info", "aichat"]);
        assert!(registry_command("unknown", "pkg").is_err());
    }

    #[test]
    fn reads_package_manager_version_fields() {
        assert_eq!(
            registry_field_version("Candidate: 1.2.3\nInstalled: 1.0.0", "Candidate").as_deref(),
            Some("1.2.3")
        );
        assert_eq!(
            registry_field_version("Version : 4.5.6", "Version").as_deref(),
            Some("4.5.6")
        );
    }

    #[test]
    fn compares_numeric_components_numerically() {
        assert_eq!(compare_versions("1.9", "1.10"), Ordering::Less);
        assert_eq!(compare_versions("1.10", "1.9"), Ordering::Greater);
        assert_eq!(compare_versions("2.0", "2.0"), Ordering::Equal);
    }

    #[test]
    fn ignores_missing_trailing_zeros() {
        assert_eq!(compare_versions("1.2", "1.2.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.2.0", "1.2"), Ordering::Equal);
        assert_eq!(compare_versions("1.2", "1.2.1"), Ordering::Less);
    }

    #[test]
    fn strips_the_version_prefix() {
        assert_eq!(compare_versions("v0.27.1", "0.27.1"), Ordering::Equal);
        assert_eq!(compare_versions("V1.0", "v1.1"), Ordering::Less);
        assert_eq!(normalize_tag(" v1.2.3 "), "1.2.3");
    }

    #[test]
    fn sorts_prereleases_before_the_release() {
        assert_eq!(compare_versions("1.0.0-beta", "1.0.0"), Ordering::Less);
        assert_eq!(compare_versions("1.0.0", "1.0.0-beta"), Ordering::Greater);
        assert_eq!(
            compare_versions("1.0.0-beta", "1.0.0-alpha"),
            Ordering::Greater
        );
    }

    #[test]
    fn tokenizes_mixed_versions() {
        assert_eq!(
            tokenize("1.2.3-rc1"),
            vec![
                Token::Num(1),
                Token::Num(2),
                Token::Num(3),
                Token::Text("rc".to_string()),
                Token::Num(1),
            ]
        );
    }

    #[test]
    fn parses_container_image_references() {
        let hub = parse_image_reference("ollama/ollama", None, None).unwrap();
        assert_eq!(
            hub,
            ImageReference {
                registry: "docker.io".to_string(),
                repository: "ollama/ollama".to_string(),
                reference: "latest".to_string(),
            }
        );
        let official = parse_image_reference("nginx", Some("1.27"), None).unwrap();
        assert_eq!(official.repository, "library/nginx");
        assert_eq!(official.reference, "1.27");
        let local = parse_image_reference("localhost:5000/team/app:1.2", None, None).unwrap();
        assert_eq!(local.registry, "localhost:5000");
        assert_eq!(local.repository, "team/app");
        assert_eq!(local.reference, "1.2");
        let digest =
            parse_image_reference("ghcr.io/org/app@sha256:abc", Some("ignored"), None).unwrap();
        assert_eq!(digest.registry, "ghcr.io");
        assert_eq!(digest.reference, "sha256:abc");
        assert!(parse_image_reference("", None, None).is_err());
    }

    #[test]
    fn fetches_docker_hub_digest_after_anonymous_token() {
        let requests = RefCell::new(Vec::new());
        let reference = parse_image_reference("ollama/ollama", Some("latest"), None).unwrap();
        let digest = fetch_registry_digest(&reference, &|url, headers| {
            requests.borrow_mut().push((
                url.to_string(),
                headers
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect::<Vec<_>>(),
            ));
            if url.starts_with("https://auth.docker.io/token") {
                return Ok(crate::artifact::Fetched {
                    status: 200,
                    body: br#"{"token":"anon-token"}"#.to_vec(),
                    final_url: None,
                });
            }
            if url.starts_with("https://registry-1.docker.io/v2/ollama/ollama/manifests/latest") {
                let authorized = headers
                    .iter()
                    .any(|(key, value)| *key == "Authorization" && *value == "Bearer anon-token");
                if !authorized {
                    return Ok(crate::artifact::Fetched {
                        status: 401,
                        body: Vec::new(),
                        final_url: None,
                    });
                }
                return Ok(crate::artifact::Fetched {
                    status: 200,
                    body: b"manifest-body".to_vec(),
                    final_url: None,
                });
            }
            Err(format!("unexpected URL {url}"))
        })
        .unwrap();
        let mut hasher = Sha256::new();
        hasher.update(b"manifest-body");
        let expected = format!(
            "sha256:{}",
            hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        assert_eq!(digest, expected);
        let requests = requests.borrow();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].0.contains("/v2/ollama/ollama/manifests/latest"));
    }

    #[test]
    fn reports_registry_errors_and_empty_manifests() {
        let reference = parse_image_reference("nginx", Some("latest"), None).unwrap();
        let error = fetch_registry_digest(&reference, &|_, _| {
            Ok(crate::artifact::Fetched {
                status: 404,
                body: Vec::new(),
                final_url: None,
            })
        })
        .unwrap_err();
        assert!(error.contains("404"));
        let error = fetch_registry_digest(&reference, &|_, _| {
            Ok(crate::artifact::Fetched {
                status: 200,
                body: Vec::new(),
                final_url: None,
            })
        })
        .unwrap_err();
        assert!(error.contains("empty manifest"));
    }

    #[test]
    fn container_update_compares_digests_and_rejects_image_tags() {
        let latest = Latest {
            version: "sha256:new".to_string(),
            source: "image".to_string(),
        };
        assert!(!update_available(MethodKind::Container, "sha256:new", &latest).unwrap());
        assert!(update_available(MethodKind::Container, "sha256:old", &latest).unwrap());
        let error =
            update_available(MethodKind::Container, "ollama/ollama:latest", &latest).unwrap_err();
        assert!(error.contains("Reinstall"));
        assert!(update_available(MethodKind::Release, "1.0", &latest).is_ok());
    }
}
