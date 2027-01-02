//! `smoke generate`: authoring-time LLM recipe generation (ROADMAP Phase 4.1).
//!
//! Builds a deterministic prompt from repository README, release metadata and
//! file list, obtains a schema-constrained candidate recipe from an
//! OpenAI-compatible endpoint (or a recorded response file for offline runs),
//! then sends the candidate through the lint + smoke gate before writing it to
//! the review output directory. The runtime application never calls an LLM.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use easyai::artifact;
use easyai::catalog::{self, Recipe};
use easyai::github::{ReleaseInfo, RepoSummary};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::fixture::FixtureSource;
use super::gate;

pub struct GenerateOptions {
    pub repo: String,
    pub out: PathBuf,
    pub prompt: Option<PathBuf>,
    pub response: Option<PathBuf>,
    pub fixtures: Option<PathBuf>,
    pub endpoint: Option<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationReport {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `passed`, `rejected`, or `invalid`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub prompt_sha256: String,
    /// Passing candidates still require human review before entering the
    /// signed catalog.
    pub review_required: bool,
}

pub fn generate(opts: &GenerateOptions) -> Result<GenerationReport, String> {
    let (owner, repo_name) = catalog::parse_github_repo_url(&opts.repo).ok_or_else(|| {
        "Enter a valid GitHub repository URL, e.g. https://github.com/owner/repo.".to_string()
    })?;
    if let Some(dir) = &opts.fixtures {
        artifact::set_source(Arc::new(FixtureSource::from_dir(dir)?));
    } else {
        artifact::reset_source();
    }

    let repo = easyai::github::repo_summary(&owner, &repo_name)?;
    let release = easyai::github::latest_release(&owner, &repo_name)
        .ok()
        .flatten();
    let readme = easyai::github::repo_readme(&owner, &repo.name)
        .ok()
        .flatten();
    let paths = easyai::github::repo_tree_paths(&owner, &repo.name, &repo.default_branch);

    let prompt = build_prompt(&repo, release.as_ref(), readme.as_deref(), &paths);
    let prompt_sha256 = sha256_hex(prompt.as_bytes());
    if let Some(path) = &opts.prompt {
        write_file(path, &format!("{prompt}\n"))?;
    }

    let model = opts
        .model
        .clone()
        .or_else(|| std::env::var("EASYAI_LLM_MODEL").ok())
        .or_else(|| std::env::var("OPENAI_MODEL").ok());
    let content = match &opts.response {
        Some(path) => {
            let raw = fs::read_to_string(path)
                .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
            response_content(&raw)
        }
        None => call_llm(&prompt, opts.endpoint.as_deref(), model.as_deref())?,
    };

    let json = match extract_json_object(&content) {
        Ok(json) => json,
        Err(err) => {
            return Ok(GenerationReport {
                repo: opts.repo.clone(),
                model,
                status: "invalid".to_string(),
                candidate_id: None,
                output: None,
                error: Some(err),
                prompt_sha256,
                review_required: false,
            });
        }
    };
    let recipe: Recipe = match serde_json::from_value(json) {
        Ok(recipe) => recipe,
        Err(err) => {
            return Ok(GenerationReport {
                repo: opts.repo.clone(),
                model,
                status: "invalid".to_string(),
                candidate_id: None,
                output: None,
                error: Some(format!("LLM output is not a valid recipe: {err}")),
                prompt_sha256,
                review_required: false,
            });
        }
    };
    if !safe_recipe_id(&recipe.id) {
        return Ok(GenerationReport {
            repo: opts.repo.clone(),
            model,
            status: "rejected".to_string(),
            candidate_id: Some(recipe.id),
            output: None,
            error: Some("candidate recipe id contains unsupported characters".to_string()),
            prompt_sha256,
            review_required: false,
        });
    }
    let candidate_id = recipe.id.clone();
    let temp_root = std::env::temp_dir().join(format!(
        "easyai-generate-{}-{}",
        std::process::id(),
        now_nanos()
    ));
    let candidate_dir = temp_root.join(&candidate_id);
    let gated = match gate::write_and_gate(&recipe, &candidate_dir, opts.fixtures.as_deref()) {
        Ok(gated) => gated,
        Err(err) => {
            let _ = fs::remove_dir_all(&temp_root);
            return Ok(GenerationReport {
                repo: opts.repo.clone(),
                model,
                status: "rejected".to_string(),
                candidate_id: Some(candidate_id),
                output: None,
                error: Some(err),
                prompt_sha256,
                review_required: false,
            });
        }
    };

    fs::create_dir_all(&opts.out)
        .map_err(|err| format!("cannot create {}: {err}", opts.out.display()))?;
    let out_path = opts.out.join(format!("{candidate_id}.json"));
    let temp_out = opts.out.join(format!(".{candidate_id}.json.tmp"));
    write_file(&temp_out, &gated.text)?;
    fs::rename(&temp_out, &out_path)
        .map_err(|err| format!("cannot write {}: {err}", out_path.display()))?;
    let _ = fs::remove_dir_all(&temp_root);
    Ok(GenerationReport {
        repo: opts.repo.clone(),
        model,
        status: "passed".to_string(),
        candidate_id: Some(candidate_id),
        output: Some(out_path.display().to_string()),
        error: None,
        prompt_sha256,
        review_required: true,
    })
}

fn safe_recipe_id(id: &str) -> bool {
    !id.trim().is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

fn write_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
        }
    }
    fs::write(path, content).map_err(|err| format!("cannot write {}: {err}", path.display()))
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn build_prompt(
    repo: &RepoSummary,
    release: Option<&ReleaseInfo>,
    readme: Option<&str>,
    paths: &[String],
) -> String {
    const MAX_README_CHARS: usize = 16_000;
    const MAX_PATHS: usize = 300;
    let schema = serde_json::from_str::<Value>(super::lint::SCHEMA_JSON)
        .and_then(|value| serde_json::to_string(&value))
        .unwrap_or_else(|_| super::lint::SCHEMA_JSON.to_string());

    let mut prompt = String::new();
    prompt.push_str(
        "You are an EasyAI catalog authoring assistant. Produce exactly one EasyAI recipe JSON object for the repository below.\n\
         Follow these rules:\n\
         - Return only the JSON object, with no markdown fences or commentary.\n\
         - The object must validate against the recipe JSON Schema included below.\n\
         - Only use method kinds: release, portable, container, package-manager, language, script, source, vcs, universal.\n\
         - Every method must declare a version source and uninstall behavior, and must match its kind's required fields.\n\
         - Prefer package-manager, container, or release methods over script/source builds when the repository supports them.\n\
         - Never use sudo, pkexec, doas, inline shell commands, recursive/force rm, absolute paths, '..' paths, or host mounts outside {app_dir}.\n\
         - Use placeholders {install_dir}, {app_dir}, and {version} where appropriate.\n\
         - Only include URLs and commands supported by the repository metadata below; do not invent assets or services.\n",
    );
    prompt.push_str("\n## Repository\n");
    prompt.push_str(&format!("- URL: {}\n", repo.html_url));
    prompt.push_str(&format!("- Name: {}\n", repo.name));
    prompt.push_str(&format!(
        "- Description: {}\n",
        repo.description.as_deref().unwrap_or("(none)")
    ));
    prompt.push_str(&format!(
        "- Homepage: {}\n",
        repo.homepage.as_deref().unwrap_or("(none)")
    ));
    prompt.push_str(&format!(
        "- Default branch: {}\n",
        if repo.default_branch.is_empty() {
            "(unknown)"
        } else {
            repo.default_branch.as_str()
        }
    ));

    prompt.push_str("\n## Latest release\n");
    match release {
        Some(release) => {
            prompt.push_str(&format!("- Tag: {}\n", release.tag_name));
            if release.assets.is_empty() {
                prompt.push_str("- Assets: (none)\n");
            } else {
                prompt.push_str("- Assets:\n");
                for asset in release.assets.iter().take(80) {
                    prompt.push_str(&format!("  - {} ({} bytes)\n", asset.name, asset.size));
                }
            }
        }
        None => prompt.push_str("- No published release was found.\n"),
    }

    prompt.push_str("\n## Repository files\n");
    let mut sorted_paths = paths.to_vec();
    sorted_paths.sort();
    sorted_paths.dedup();
    if sorted_paths.is_empty() {
        prompt.push_str("(file list unavailable)\n");
    } else {
        for path in sorted_paths.iter().take(MAX_PATHS) {
            prompt.push_str(&format!("- {path}\n"));
        }
        if sorted_paths.len() > MAX_PATHS {
            prompt.push_str(&format!(
                "- ... and {} more files\n",
                sorted_paths.len() - MAX_PATHS
            ));
        }
    }

    prompt.push_str("\n## README\n");
    match readme {
        Some(readme) => {
            let excerpt: String = readme.chars().take(MAX_README_CHARS).collect();
            prompt.push_str(&excerpt);
            if !excerpt.ends_with('\n') {
                prompt.push('\n');
            }
        }
        None => prompt.push_str("(README unavailable)\n"),
    }

    prompt.push_str("\n## Recipe JSON Schema\n");
    prompt.push_str(&schema);
    prompt.push_str("\n\nReturn the recipe JSON object now.\n");
    prompt
}

fn response_content(raw: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(raw) {
        if let Some(content) = value
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
        {
            return content.to_string();
        }
        if let Some(content) = value.pointer("/choices/0/text").and_then(Value::as_str) {
            return content.to_string();
        }
        if let Some(content) = value.get("content").and_then(Value::as_str) {
            return content.to_string();
        }
    }
    raw.to_string()
}

pub fn extract_json_object(raw: &str) -> Result<Value, String> {
    let text = raw.trim();
    let start = text
        .find('{')
        .ok_or_else(|| "LLM response contains no JSON object".to_string())?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut end = None;
    for (offset, ch) in text[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(start + offset + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end.ok_or_else(|| "LLM response contains an incomplete JSON object".to_string())?;
    serde_json::from_str(&text[start..end])
        .map_err(|err| format!("LLM response JSON is invalid: {err}"))
}

fn resolve_endpoint(explicit: Option<&str>) -> String {
    if let Some(endpoint) = explicit.filter(|value| !value.trim().is_empty()) {
        return endpoint.trim().to_string();
    }
    if let Ok(endpoint) = std::env::var("EASYAI_LLM_ENDPOINT") {
        if !endpoint.trim().is_empty() {
            return endpoint.trim().to_string();
        }
    }
    if let Ok(base) = std::env::var("OPENAI_BASE_URL") {
        let base = base.trim().trim_end_matches('/');
        if !base.is_empty() {
            if base.ends_with("/chat/completions") {
                return base.to_string();
            }
            return format!("{base}/chat/completions");
        }
    }
    "https://api.openai.com/v1/chat/completions".to_string()
}

fn call_llm(prompt: &str, endpoint: Option<&str>, model: Option<&str>) -> Result<String, String> {
    let endpoint = resolve_endpoint(endpoint);
    let model = model
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("gpt-4.1-mini");
    let api_key = std::env::var("EASYAI_LLM_API_KEY")
        .ok()
        .or_else(|| std::env::var("OPENAI_API_KEY").ok())
        .filter(|value| !value.trim().is_empty());
    if api_key.is_none() && endpoint.contains("api.openai.com") {
        return Err(
            "No LLM API key configured; set EASYAI_LLM_API_KEY or OPENAI_API_KEY (or pass --response for an offline recorded response)."
                .to_string(),
        );
    }
    easyai::proxy::init();
    let client = reqwest::blocking::Client::builder()
        .user_agent("EasyAI-smoke/0.1")
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|err| format!("cannot create HTTP client: {err}"))?;
    let body = serde_json::json!({
        "model": model,
        "temperature": 0,
        "response_format": { "type": "json_object" },
        "messages": [
            { "role": "system", "content": "You return only valid JSON matching the supplied JSON Schema." },
            { "role": "user", "content": prompt }
        ]
    });
    let mut request = client.post(&endpoint).json(&body);
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request
        .send()
        .map_err(|err| format!("LLM request failed: {err}"))?;
    let status = response.status();
    let text = response
        .text()
        .map_err(|err| format!("cannot read LLM response: {err}"))?;
    if !status.is_success() {
        let excerpt: String = text.chars().take(500).collect();
        return Err(format!("LLM endpoint returned {status}: {excerpt}"));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|err| format!("LLM endpoint returned invalid JSON: {err}"))?;
    let content = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/choices/0/text").and_then(Value::as_str))
        .ok_or_else(|| "LLM response has no choices[0].message.content".to_string())?;
    Ok(content.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> RepoSummary {
        RepoSummary {
            name: "demo".to_string(),
            html_url: "https://github.com/owner/demo".to_string(),
            description: Some("Demo app".to_string()),
            homepage: Some("https://demo.example".to_string()),
            logo: None,
            default_branch: "main".to_string(),
        }
    }

    #[test]
    fn prompt_contains_repository_release_files_readme_and_schema() {
        let release = ReleaseInfo {
            tag_name: "v1.2.3".to_string(),
            assets: vec![easyai::github::ReleaseAsset {
                name: "demo-linux-x86_64.tar.gz".to_string(),
                size: 42,
            }],
        };
        let prompt = build_prompt(
            &repo(),
            Some(&release),
            Some("Install with `brew install demo`."),
            &["Cargo.toml".to_string(), "README.md".to_string()],
        );
        assert!(prompt.contains("https://github.com/owner/demo"));
        assert!(prompt.contains("v1.2.3"));
        assert!(prompt.contains("demo-linux-x86_64.tar.gz"));
        assert!(prompt.contains("brew install demo"));
        assert!(prompt.contains("Cargo.toml"));
        assert!(prompt.contains("\"$defs\""));
        assert!(prompt.contains("Return the recipe JSON object now."));
    }

    #[test]
    fn extracts_json_from_fenced_and_prose_responses() {
        let fenced = "Here you go:\n```json\n{\"id\":\"demo\",\"name\":\"Demo\"}\n```\n";
        let value = extract_json_object(fenced).unwrap();
        assert_eq!(value["id"], "demo");
        let nested = "prefix {\"id\":\"demo\",\"name\":\"Demo\",\"description\":\"a {b}\"} suffix";
        let value = extract_json_object(nested).unwrap();
        assert_eq!(value["description"], "a {b}");
        assert!(extract_json_object("no json here").is_err());
    }

    #[test]
    fn reads_chat_completion_or_raw_response_files() {
        let chat = serde_json::json!({
            "choices": [{ "message": { "content": "{\"id\":\"demo\"}" } }]
        });
        assert_eq!(response_content(&chat.to_string()), "{\"id\":\"demo\"}");
        assert_eq!(response_content("{\"id\":\"raw\"}"), "{\"id\":\"raw\"}");
    }
}
