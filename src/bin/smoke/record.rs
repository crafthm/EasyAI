//! `smoke record`: record GitHub API responses, README, repository metadata and
//! release assets as fixtures for pinned-mode smoke runs and the inference
//! regression corpus.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use easyai::artifact::{self, Fetched};

use super::fixture::{sha256_hex, FixtureEntry, FixtureIndex};

pub struct RecordOptions {
    pub repo: String,
    pub out: PathBuf,
    pub assets: Vec<String>,
    /// Also record the repository metadata, README, tree, commit and package
    /// manifests consumed by the import inference chain (ROADMAP Phase 2).
    pub inference: bool,
}

fn parse_repo(input: &str) -> Result<(String, String), String> {
    let trimmed = input.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let rest = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("github.com/"))
        .unwrap_or(trimmed);
    let mut parts = rest.split('/');
    let owner = parts.next().unwrap_or("").trim();
    let repo = parts.next().unwrap_or("").trim();
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return Err(format!(
            "invalid repository '{input}': expected https://github.com/<owner>/<repo>"
        ));
    }
    Ok((owner.to_string(), repo.to_string()))
}

fn fetch_with_auth(url: &str, headers: &[(&str, &str)]) -> Result<Fetched, String> {
    let token = std::env::var("GITHUB_TOKEN").ok();
    let auth = token
        .filter(|_| url.starts_with("https://api.github.com/"))
        .map(|token| format!("Bearer {token}"));
    let mut all: Vec<(&str, &str)> = headers.to_vec();
    if let Some(auth) = &auth {
        all.push(("Authorization", auth.as_str()));
    }
    artifact::fetch(url, &all).map_err(|err| format!("could not reach {url}: {err}"))
}

fn record_body(
    out: &Path,
    index: &mut FixtureIndex,
    url: &str,
    status: u16,
    final_url: Option<String>,
    file: &str,
    body: &[u8],
) -> Result<(), String> {
    let path = out.join(file);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    }
    fs::write(&path, body).map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    index.upsert(FixtureEntry {
        url: url.to_string(),
        status: Some(status),
        final_url,
        file: file.to_string(),
        sha256: Some(sha256_hex(body)),
    });
    Ok(())
}

fn record_fetch(
    out: &Path,
    index: &mut FixtureIndex,
    url: &str,
    headers: &[(&str, &str)],
    file: &str,
) -> Result<Fetched, String> {
    let response = fetch_with_auth(url, headers)?;
    record_body(
        out,
        index,
        url,
        response.status,
        response.final_url.clone(),
        file,
        &response.body,
    )?;
    Ok(response)
}

/// Keeps only the tree entries the import inference chain reads (Dockerfile,
/// Compose and workspace package manifests). The raw recursive tree of a large
/// repository is tens of megabytes; everything else only feeds logo discovery,
/// which is not part of the inference regression corpus.
fn prune_tree_body(body: &[u8]) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.to_vec();
    };
    let Some(entries) = value
        .get("tree")
        .and_then(serde_json::Value::as_array)
        .cloned()
    else {
        return body.to_vec();
    };
    let filtered: Vec<serde_json::Value> = entries
        .into_iter()
        .filter(|entry| {
            entry.get("type").and_then(serde_json::Value::as_str) == Some("blob")
                && entry
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(tree_path_relevant)
        })
        .collect();
    if let Some(object) = value.as_object_mut() {
        object.insert("tree".to_string(), serde_json::Value::Array(filtered));
    }
    serde_json::to_vec(&value).unwrap_or_else(|_| body.to_vec())
}

fn tree_path_relevant(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or("");
    if base.starts_with("dockerfile") || base == "containerfile" || base.contains("compose") {
        return true;
    }
    let parts: Vec<&str> = path.split('/').collect();
    parts.len() == 3 && matches!(parts[0], "apps" | "packages") && parts[2] == "package.json"
}

fn manifest_candidates(
    owner: &str,
    repo: &str,
    branch: &str,
    tree_body: Option<&[u8]>,
    out: &Path,
    index: &mut FixtureIndex,
) -> Result<(), String> {
    if branch.is_empty() {
        return Ok(());
    }
    const FIXED: [&str; 6] = [
        "package.json",
        "cli/package.json",
        "packages/cli/package.json",
        "server/package.json",
        "packages/server/package.json",
        "packages/core/package.json",
    ];
    let mut tree_paths: HashSet<String> = HashSet::new();
    if let Some(body) = tree_body {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
            if let Some(entries) = value.get("tree").and_then(serde_json::Value::as_array) {
                for entry in entries {
                    if entry.get("type").and_then(serde_json::Value::as_str) != Some("blob") {
                        continue;
                    }
                    if let Some(path) = entry.get("path").and_then(serde_json::Value::as_str) {
                        tree_paths.insert(path.to_string());
                    }
                }
            }
        }
    }
    let mut paths: Vec<String> = FIXED
        .iter()
        .filter(|path| tree_paths.is_empty() || tree_paths.contains(**path))
        .map(|path| (*path).to_string())
        .collect();
    for path in &tree_paths {
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() == 3 && matches!(parts[0], "apps" | "packages") && parts[2] == "package.json"
        {
            paths.push(path.clone());
        }
    }
    paths.sort();
    paths.dedup();
    paths.truncate(32);
    for path in paths {
        let url = format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/{path}");
        let response = fetch_with_auth(&url, &[])?;
        if !response.is_success() {
            continue;
        }
        let file = format!("file-{}", path.replace('/', "__"));
        record_body(
            out,
            index,
            &url,
            response.status,
            response.final_url,
            &file,
            &response.body,
        )?;
    }
    Ok(())
}

fn asset_looks_installable(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("sha256")
        || lower.ends_with(".sha256")
        || lower.ends_with(".sig")
        || lower.ends_with(".asc")
        || lower.contains("source")
        || lower.contains("debug")
        || lower.contains("symbols")
    {
        return false;
    }
    [
        ".tar.gz",
        ".tgz",
        ".tar.zst",
        ".zip",
        ".7z",
        ".tar",
        ".deb",
        ".rpm",
        ".appimage",
        ".snap",
        ".flatpak",
        ".exe",
        ".msi",
        ".dmg",
        ".pkg",
    ]
    .iter()
    .any(|suffix| lower.ends_with(suffix))
}

fn record_inference_inputs(
    owner: &str,
    repo: &str,
    assets: &[String],
    out: &Path,
    index: &mut FixtureIndex,
) -> Result<String, String> {
    let repo_url = format!("https://api.github.com/repos/{owner}/{repo}");
    println!("recording {repo_url}");
    let response = record_fetch(out, index, &repo_url, &[], "repo.json")?;
    if !response.is_success() {
        return Err(format!(
            "GitHub API returned {} for {owner}/{repo}",
            response.status
        ));
    }
    let repo_json: serde_json::Value = serde_json::from_slice(&response.body)
        .map_err(|err| format!("invalid repository metadata: {err}"))?;
    let branch = repo_json
        .get("default_branch")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    // The engine resolves the canonical repository name from the metadata and
    // uses it for README/tree/commit/manifest and asset URLs.
    let repo = repo_json
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(repo)
        .to_string();

    let readme_url = format!("https://api.github.com/repos/{owner}/{repo}/readme");
    println!("recording {readme_url}");
    let readme = record_fetch(
        out,
        index,
        &readme_url,
        &[("Accept", "application/vnd.github.raw")],
        "readme.txt",
    )?;
    let readme_lower = if readme.is_success() {
        String::from_utf8_lossy(&readme.body).to_ascii_lowercase()
    } else {
        String::new()
    };
    let mentions_docker = readme_lower.contains("docker") || readme_lower.contains("podman");
    let needs_tree = mentions_docker || !assets.iter().any(|asset| asset_looks_installable(asset));
    let mentions_build = readme_lower.contains("docker build")
        || readme_lower.contains("docker compose")
        || readme_lower.contains("docker-compose")
        || readme_lower.contains("podman build")
        || readme_lower.contains("podman compose");

    if !branch.is_empty() && needs_tree {
        let tree_url =
            format!("https://api.github.com/repos/{owner}/{repo}/git/trees/{branch}?recursive=1");
        println!("recording {tree_url}");
        let tree = fetch_with_auth(&tree_url, &[])?;
        let full_tree = tree.is_success().then_some(tree.body.as_slice());
        let stored_tree = if full_tree.is_some() {
            prune_tree_body(&tree.body)
        } else {
            tree.body.clone()
        };
        record_body(
            out,
            index,
            &tree_url,
            tree.status,
            tree.final_url,
            "tree.json",
            &stored_tree,
        )?;
        manifest_candidates(owner, &repo, &branch, full_tree, out, index)?;
        if mentions_build {
            let commit_url =
                format!("https://api.github.com/repos/{owner}/{repo}/commits/{branch}");
            println!("recording {commit_url}");
            record_fetch(out, index, &commit_url, &[], "commit.json")?;
        }
    }
    Ok(repo)
}

pub fn record(opts: &RecordOptions) -> Result<(), String> {
    let (owner, repo) = parse_repo(&opts.repo)?;
    let api_url = format!("https://api.github.com/repos/{owner}/{repo}/releases/latest");
    println!("recording {api_url}");
    fs::create_dir_all(&opts.out)
        .map_err(|err| format!("cannot create {}: {err}", opts.out.display()))?;
    let mut index = FixtureIndex::load(&opts.out).unwrap_or_default();
    let api_file = format!("{owner}-{repo}-releases-latest.json");
    let response = record_fetch(&opts.out, &mut index, &api_url, &[], &api_file)?;
    let (tag, assets) = if response.status == 404 {
        println!("no latest release published");
        (String::new(), Vec::new())
    } else if !response.is_success() {
        return Err(format!(
            "GitHub API returned {} for {owner}/{repo}",
            response.status
        ));
    } else {
        let release: serde_json::Value = serde_json::from_slice(&response.body)
            .map_err(|err| format!("invalid release metadata: {err}"))?;
        let tag = release
            .get("tag_name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "release metadata has no tag_name".to_string())?
            .to_string();
        let assets: Vec<String> = release
            .get("assets")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        item.get("name")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        println!("latest release: {tag}");
        for asset in &assets {
            println!("  asset: {asset}");
        }
        (tag, assets)
    };

    let canonical_repo = if opts.inference {
        record_inference_inputs(&owner, &repo, &assets, &opts.out, &mut index)?
    } else {
        repo.clone()
    };

    if opts.assets.is_empty() {
        println!("no --asset given; recorded the API response only");
    }
    for asset in &opts.assets {
        if !assets.iter().any(|name| name == asset) {
            return Err(format!(
                "release {tag} of {owner}/{repo} has no asset '{asset}'"
            ));
        }
        let url =
            format!("https://github.com/{owner}/{canonical_repo}/releases/download/{tag}/{asset}");
        println!("recording {url}");
        let destination = opts.out.join(asset);
        let mut last_report = Instant::now();
        artifact::download(&url, &destination, &mut |downloaded, total| {
            if last_report.elapsed().as_secs() >= 2 {
                last_report = Instant::now();
                match total {
                    Some(total) if total > 0 => {
                        println!("  {} / {} bytes", downloaded, total);
                    }
                    _ => println!("  {downloaded} bytes"),
                }
            }
            Ok(())
        })
        .map_err(|err| format!("download failed: {err}"))?;
        let bytes = fs::read(&destination)
            .map_err(|err| format!("cannot read {}: {err}", destination.display()))?;
        let sha = sha256_hex(&bytes);
        println!("  sha256: {sha}");
        index.upsert(FixtureEntry {
            url,
            status: None,
            final_url: None,
            file: asset.clone(),
            sha256: Some(sha),
        });
    }

    index.save(&opts.out)?;
    println!("fixtures written to {}", opts.out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_repo, prune_tree_body};

    #[test]
    fn prunes_tree_to_inference_relevant_entries() {
        let body = br#"{
            "sha": "abc",
            "tree": [
                {"path": "src/main.rs", "type": "blob"},
                {"path": "Dockerfile", "type": "blob"},
                {"path": "deploy/docker-compose.yml", "type": "blob"},
                {"path": "apps/web/package.json", "type": "blob"},
                {"path": "packages/core/package.json", "type": "blob"},
                {"path": "packages", "type": "tree"}
            ],
            "truncated": false
        }"#;
        let pruned: serde_json::Value = serde_json::from_slice(&prune_tree_body(body)).unwrap();
        let paths: Vec<&str> = pruned["tree"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths,
            vec![
                "Dockerfile",
                "deploy/docker-compose.yml",
                "apps/web/package.json",
                "packages/core/package.json"
            ]
        );
        assert_eq!(pruned["sha"], "abc");
    }

    #[test]
    fn parses_repository_inputs() {
        assert_eq!(
            parse_repo("https://github.com/ollama/ollama").unwrap(),
            ("ollama".to_string(), "ollama".to_string())
        );
        assert_eq!(
            parse_repo("https://github.com/owner/repo.git").unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
        assert_eq!(
            parse_repo("owner/repo").unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
        assert!(parse_repo("https://github.com/owner").is_err());
    }
}
