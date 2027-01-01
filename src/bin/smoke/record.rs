//! `smoke record`: record GitHub API responses and release assets as fixtures
//! for pinned-mode smoke runs and the inference regression corpus.

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use easyai::artifact;

use super::fixture::{sha256_hex, FixtureEntry, FixtureIndex};

pub struct RecordOptions {
    pub repo: String,
    pub out: PathBuf,
    pub assets: Vec<String>,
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

pub fn record(opts: &RecordOptions) -> Result<(), String> {
    let (owner, repo) = parse_repo(&opts.repo)?;
    let api_url = format!("https://api.github.com/repos/{owner}/{repo}/releases/latest");
    println!("recording {api_url}");
    let response =
        artifact::fetch(&api_url, &[]).map_err(|err| format!("could not reach GitHub: {err}"))?;
    if !response.is_success() {
        return Err(format!(
            "GitHub API returned {} for {owner}/{repo}",
            response.status
        ));
    }

    fs::create_dir_all(&opts.out)
        .map_err(|err| format!("cannot create {}: {err}", opts.out.display()))?;
    let mut index = FixtureIndex::load(&opts.out).unwrap_or_default();
    let api_file = format!("{owner}-{repo}-releases-latest.json");
    fs::write(opts.out.join(&api_file), &response.body)
        .map_err(|err| format!("cannot write fixture: {err}"))?;
    index.upsert(FixtureEntry {
        url: api_url.clone(),
        status: Some(response.status),
        final_url: response.final_url.clone(),
        file: api_file,
        sha256: Some(sha256_hex(&response.body)),
    });

    let release: serde_json::Value = serde_json::from_slice(&response.body)
        .map_err(|err| format!("invalid release metadata: {err}"))?;
    let tag = release
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "release metadata has no tag_name".to_string())?;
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

    if opts.assets.is_empty() {
        println!("no --asset given; recorded the API response only");
    }
    for asset in &opts.assets {
        if !assets.iter().any(|name| name == asset) {
            return Err(format!(
                "release {tag} of {owner}/{repo} has no asset '{asset}'"
            ));
        }
        let url = format!("https://github.com/{owner}/{repo}/releases/download/{tag}/{asset}");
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
    use super::parse_repo;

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
