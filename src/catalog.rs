use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::events::EventSink;
use crate::resolve::MethodOption;

const BUNDLED_RECIPES: &[&str] = &[
    include_str!("../catalog/ollama.json"),
    include_str!("../catalog/aichat.json"),
    include_str!("../catalog/aider-desk.json"),
    include_str!("../catalog/antigravity.json"),
    include_str!("../catalog/anythingllm.json"),
    include_str!("../catalog/chatall.json"),
    include_str!("../catalog/chatboxai.json"),
    include_str!("../catalog/chatgpt.json"),
    include_str!("../catalog/cherry-studio.json"),
    include_str!("../catalog/claude-code.json"),
    include_str!("../catalog/claude.json"),
    include_str!("../catalog/codex-monitor.json"),
    include_str!("../catalog/codex.json"),
    include_str!("../catalog/copilot-cli.json"),
    include_str!("../catalog/cursor-cli.json"),
    include_str!("../catalog/cursor.json"),
    include_str!("../catalog/fabric-ai.json"),
    include_str!("../catalog/gemini-api-cli.json"),
    include_str!("../catalog/github-copilot.json"),
    include_str!("../catalog/goose-cli.json"),
    include_str!("../catalog/gptscript.json"),
    include_str!("../catalog/hf.json"),
    include_str!("../catalog/jan.json"),
    include_str!("../catalog/kirocrew.json"),
    include_str!("../catalog/llama-cpp.json"),
    include_str!("../catalog/llama-swap.json"),
    include_str!("../catalog/llamafile.json"),
    include_str!("../catalog/llm.json"),
    include_str!("../catalog/llmfit.json"),
    include_str!("../catalog/lmstudio.json"),
    include_str!("../catalog/lobehub.json"),
    include_str!("../catalog/localai.json"),
    include_str!("../catalog/mlx-lm.json"),
    include_str!("../catalog/mlx.json"),
    include_str!("../catalog/mods.json"),
    include_str!("../catalog/ncnn.json"),
    include_str!("../catalog/nextai-translator.json"),
    include_str!("../catalog/nextchat.json"),
    include_str!("../catalog/onnxruntime.json"),
    include_str!("../catalog/openai-cli.json"),
    include_str!("../catalog/openai-whisper.json"),
    include_str!("../catalog/opencode-desktop.json"),
    include_str!("../catalog/opencode.json"),
    include_str!("../catalog/opencodex.json"),
    include_str!("../catalog/openwebui.json"),
    include_str!("../catalog/oterm.json"),
    include_str!("../catalog/pi-coding-agent.json"),
    include_str!("../catalog/pytorch.json"),
    include_str!("../catalog/qwen-code.json"),
    include_str!("../catalog/tabby-agent.json"),
    include_str!("../catalog/tesseract.json"),
    include_str!("../catalog/tgpt.json"),
    include_str!("../catalog/umi-ocr-paddle.json"),
    include_str!("../catalog/umi-ocr.json"),
    include_str!("../catalog/weaviate.json"),
    include_str!("../catalog/whisper-cpp.json"),
    include_str!("../catalog/win-codexbar.json"),
    include_str!("../catalog/windsurf.json"),
    include_str!("../catalog/zed.json"),
];
const IMPORT_SUBDIR: &str = "catalog/imported";
const COMMUNITY_SUBDIR: &str = "catalog/community";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Recipe {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub glyph: String,
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub icon: String,
    /// Imported from a repository URL; metadata only.
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub category: Option<Category>,
    #[serde(default)]
    pub methods: Vec<Method>,
    #[serde(default)]
    pub usage: Option<Usage>,
    /// Install method chosen when the app was imported, used as the default
    /// selection in the install dialog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_method_id: Option<String>,
    #[serde(default, rename = "install", skip_serializing_if = "Option::is_none")]
    pub legacy_install: Option<serde_json::Value>,
    #[serde(default, rename = "service", skip_serializing_if = "Option::is_none")]
    pub legacy_service: Option<serde_json::Value>,
    #[serde(default, rename = "uninstall", skip_serializing_if = "Option::is_none")]
    pub legacy_uninstall: Option<serde_json::Value>,
    /// Smoke-harness verification metadata: which scopes passed and whether
    /// nightly drift marked the recipe stale. Distinct from
    /// `Provenance.verified` (start-contract level).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<RecipeVerification>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MethodKind {
    Release,
    Portable,
    Container,
    PackageManager,
    Language,
    Script,
    Source,
    Vcs,
    Universal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    LlmRuntime,
    WebUi,
    ImageGeneration,
    CliTool,
    DesktopApp,
}

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Category::LlmRuntime => "llm-runtime",
            Category::WebUi => "web-ui",
            Category::ImageGeneration => "image-generation",
            Category::CliTool => "cli-tool",
            Category::DesktopApp => "desktop-app",
        }
    }
}

impl MethodKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MethodKind::Release => "release",
            MethodKind::Portable => "portable",
            MethodKind::Container => "container",
            MethodKind::PackageManager => "package-manager",
            MethodKind::Language => "language",
            MethodKind::Script => "script",
            MethodKind::Source => "source",
            MethodKind::Vcs => "vcs",
            MethodKind::Universal => "universal",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Method {
    pub id: String,
    pub kind: MethodKind,
    /// Human-readable name from the upstream release asset, without the
    /// `{version}` template used for downloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub when: MethodWhen,
    #[serde(default)]
    pub prefer: i32,
    #[serde(default)]
    pub advanced: bool,
    #[serde(default)]
    pub elevation: bool,
    pub version: Option<VersionSource>,
    pub service: Option<Service>,
    /// Whether Start/Stop are offered for this method. `None` keeps the legacy
    /// behaviour: a method is manageable when it declares a service. Generated
    /// recipes set this to `false` explicitly because an executable in the
    /// release archive is not a long-running service by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manageable: Option<bool>,
    /// Direct launch command for applications that are not long-running
    /// services. Service commands take precedence when both are declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<Vec<String>>,
    pub uninstall: Option<Uninstall>,
    pub size: Option<u64>,
    pub source: Option<MethodSource>,
    pub image: Option<ImageSpec>,
    /// Builds a local container image from a checked-out repository instead of
    /// pulling an existing image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_build: Option<ContainerBuildSpec>,
    /// Runs a repository's Docker Compose file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compose: Option<ComposeSpec>,
    pub package: Option<PackageSpec>,
    pub language: Option<LanguageSpec>,
    pub script: Option<ScriptSpec>,
    pub universal: Option<UniversalSpec>,
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MethodWhen {
    #[serde(default)]
    pub os: Vec<String>,
    #[serde(default)]
    pub arch: Vec<String>,
    #[serde(default)]
    pub gpu: Vec<String>,
    #[serde(default)]
    pub runtime: Vec<String>,
    #[serde(default)]
    pub manager: Vec<String>,
    #[serde(default)]
    pub toolchain: Vec<String>,
    pub min_ram_mb: Option<u64>,
    pub min_disk_mb: Option<u64>,
}

impl MethodWhen {
    pub fn matches_platform(&self, os: &str, arch: &str) -> bool {
        (self.os.is_empty() || self.os.iter().any(|item| item == os))
            && (self.arch.is_empty() || self.arch.iter().any(|item| item == arch))
    }

    pub fn matches_gpu(&self, gpus: &[String]) -> bool {
        self.gpu.is_empty()
            || self
                .gpu
                .iter()
                .any(|required| gpus.iter().any(|available| available == required))
    }

    pub fn matches_runtimes(&self, runtimes: &HashSet<String>) -> bool {
        self.runtime.is_empty()
            || self
                .runtime
                .iter()
                .any(|required| runtimes.contains(required))
    }

    pub fn matches_managers(&self, managers: &HashSet<String>) -> bool {
        self.manager.is_empty()
            || self
                .manager
                .iter()
                .any(|required| managers.contains(required))
    }

    pub fn matches_toolchains(&self, toolchains: &HashSet<String>) -> bool {
        self.toolchain.is_empty()
            || self
                .toolchain
                .iter()
                .any(|required| toolchains.contains(required))
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Usage {
    pub ui_url: Option<String>,
    pub website: Option<String>,
    pub api: Option<ApiUsage>,
    pub docs_url: Option<String>,
    #[serde(default)]
    pub cli: Vec<CliUsage>,
    pub launch: Option<LaunchUsage>,
    #[serde(default)]
    pub inferred: bool,
    pub source: Option<String>,
    pub confidence: Option<String>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ApiUsage {
    pub base_url: Option<String>,
    pub openai_base_url: Option<String>,
    pub docs_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CliUsage {
    #[serde(default)]
    pub id: Option<String>,
    pub label: String,
    pub command: String,
    /// Short explanation of what the command does, extracted from `--help`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LaunchUsage {
    pub command: String,
    pub source: Option<String>,
    pub confidence: Option<String>,
}

impl CliUsage {
    pub fn resolved_id(&self) -> String {
        self.id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| format!("cli-{}", slug(&self.label)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageItem {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub value: String,
    pub is_url: bool,
}

fn slug(value: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "item".to_string()
    } else {
        slug
    }
}

impl Usage {
    pub fn validate(&self, recipe_id: &str) -> Result<(), String> {
        for (label, url) in self.urls_with_labels() {
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(format!(
                    "Recipe '{}' usage {label} has an invalid URL '{}'.",
                    recipe_id, url
                ));
            }
        }
        for item in &self.cli {
            if item.label.trim().is_empty() || item.command.trim().is_empty() {
                return Err(format!(
                    "Recipe '{}' has an empty usage CLI entry.",
                    recipe_id
                ));
            }
        }
        let mut ids = HashSet::new();
        for item in self.items() {
            if !ids.insert(item.id.clone()) {
                return Err(format!(
                    "Recipe '{}' has duplicate usage item id '{}'.",
                    recipe_id, item.id
                ));
            }
        }
        Ok(())
    }

    pub fn items(&self) -> Vec<UsageItem> {
        let mut items = Vec::new();
        if let Some(url) = &self.website {
            items.push(UsageItem {
                id: "website".to_string(),
                kind: "website".to_string(),
                label: "Website".to_string(),
                value: url.clone(),
                is_url: true,
            });
        }
        if let Some(url) = &self.ui_url {
            items.push(UsageItem {
                id: "ui".to_string(),
                kind: "web-ui".to_string(),
                label: "Web UI".to_string(),
                value: url.clone(),
                is_url: true,
            });
        }
        if let Some(api) = &self.api {
            if let Some(url) = &api.base_url {
                items.push(UsageItem {
                    id: "api-base".to_string(),
                    kind: "api".to_string(),
                    label: "API base".to_string(),
                    value: url.clone(),
                    is_url: true,
                });
            }
            if let Some(url) = &api.openai_base_url {
                items.push(UsageItem {
                    id: "openai-base".to_string(),
                    kind: "openai".to_string(),
                    label: "OpenAI-compatible".to_string(),
                    value: url.clone(),
                    is_url: true,
                });
            }
            if let Some(url) = &api.docs_url {
                items.push(UsageItem {
                    id: "api-docs".to_string(),
                    kind: "docs".to_string(),
                    label: "API documentation".to_string(),
                    value: url.clone(),
                    is_url: true,
                });
            }
        }
        if let Some(url) = &self.docs_url {
            items.push(UsageItem {
                id: "docs".to_string(),
                kind: "docs".to_string(),
                label: "Documentation".to_string(),
                value: url.clone(),
                is_url: true,
            });
        }
        for cli in &self.cli {
            items.push(UsageItem {
                id: cli.resolved_id(),
                kind: "cli".to_string(),
                label: cli.label.clone(),
                value: cli.command.clone(),
                is_url: false,
            });
        }
        if let Some(launch) = &self.launch {
            items.push(UsageItem {
                id: "launch".to_string(),
                kind: "launch".to_string(),
                label: "Launch".to_string(),
                value: launch.command.clone(),
                is_url: false,
            });
        }
        items
    }

    pub fn merge(defaults: Option<&Usage>, overrides: Option<&Usage>) -> Option<Usage> {
        match (defaults, overrides) {
            (None, None) => None,
            (Some(defaults), None) => Some(defaults.clone()),
            (None, Some(overrides)) => Some(overrides.clone()),
            (Some(defaults), Some(overrides)) => Some(Usage {
                ui_url: overrides.ui_url.clone().or_else(|| defaults.ui_url.clone()),
                website: overrides
                    .website
                    .clone()
                    .or_else(|| defaults.website.clone()),
                api: merge_api(defaults.api.as_ref(), overrides.api.as_ref()),
                docs_url: overrides
                    .docs_url
                    .clone()
                    .or_else(|| defaults.docs_url.clone()),
                cli: overrides.cli.clone(),
                launch: overrides.launch.clone().or_else(|| defaults.launch.clone()),
                inferred: overrides.inferred || defaults.inferred,
                source: overrides.source.clone().or_else(|| defaults.source.clone()),
                confidence: overrides
                    .confidence
                    .clone()
                    .or_else(|| defaults.confidence.clone()),
                notes: overrides.notes.clone().or_else(|| defaults.notes.clone()),
            }),
        }
    }

    pub fn declares(&self, url: &str) -> bool {
        self.declared_urls().iter().any(|declared| declared == url)
    }

    pub fn declared_urls(&self) -> Vec<String> {
        let mut urls = Vec::new();
        for (_, url) in self.urls_with_labels() {
            if !urls.iter().any(|existing| existing == url) {
                urls.push(url.to_string());
            }
        }
        urls
    }

    fn urls_with_labels(&self) -> Vec<(&'static str, &str)> {
        let mut urls = Vec::new();
        if let Some(url) = &self.ui_url {
            urls.push(("ui_url", url.as_str()));
        }
        if let Some(url) = &self.website {
            urls.push(("website", url.as_str()));
        }
        if let Some(api) = &self.api {
            if let Some(url) = &api.base_url {
                urls.push(("api.base_url", url.as_str()));
            }
            if let Some(url) = &api.openai_base_url {
                urls.push(("api.openai_base_url", url.as_str()));
            }
            if let Some(url) = &api.docs_url {
                urls.push(("api.docs_url", url.as_str()));
            }
        }
        if let Some(url) = &self.docs_url {
            urls.push(("docs_url", url.as_str()));
        }
        urls
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VersionSource {
    #[serde(rename = "type")]
    pub kind: String,
    pub repo: Option<String>,
    pub command: Option<Vec<String>>,
    pub package: Option<String>,
    pub image: Option<String>,
}

/// How EasyAI decides that a started process is ready and stays healthy.
/// HTTP is only one option: most CLIs and daemons expose no HTTP endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HealthCheck {
    Http {
        url: String,
    },
    Exec {
        command: Vec<String>,
    },
    /// Runs a status command and requires its output to contain a marker.
    /// Some CLIs (for example `multica daemon status`) exit 0 even when the
    /// service is stopped, so the exit code alone is not a health signal.
    ExecOutput {
        command: Vec<String>,
        contains: String,
    },
    Port {
        port: u16,
    },
    Process,
    None,
}

impl HealthCheck {
    /// Checks that are actively polled rather than implied by the PID file.
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            HealthCheck::Http { .. }
                | HealthCheck::Exec { .. }
                | HealthCheck::ExecOutput { .. }
                | HealthCheck::Port { .. }
        )
    }

    pub fn label(&self) -> &'static str {
        match self {
            HealthCheck::Http { .. } => "http",
            HealthCheck::Exec { .. } => "exec",
            HealthCheck::ExecOutput { .. } => "exec-output",
            HealthCheck::Port { .. } => "port",
            HealthCheck::Process => "process",
            HealthCheck::None => "none",
        }
    }

    pub fn validate(&self, recipe_id: &str, method_id: &str) -> Result<(), String> {
        let invalid = |reason: &str| {
            format!(
                "Recipe '{recipe_id}' method '{method_id}' has an invalid {reason} health check."
            )
        };
        match self {
            HealthCheck::Http { url }
                if !(url.starts_with("http://") || url.starts_with("https://")) =>
            {
                Err(invalid("http"))
            }
            HealthCheck::Exec { command } if command.is_empty() => Err(invalid("exec")),
            HealthCheck::ExecOutput { command, contains }
                if command.is_empty() || contains.trim().is_empty() =>
            {
                Err(invalid("exec-output"))
            }
            HealthCheck::Port { port } if *port == 0 => Err(invalid("port")),
            _ => Ok(()),
        }
    }
}

/// Whether the start command stays in the foreground or daemonizes itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DetachMode {
    #[default]
    Foreground,
    Daemonize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StopSpec {
    #[default]
    ProcessGroup,
    Command {
        command: Vec<String>,
    },
}

/// Where a start contract came from, so an inferred guess is never treated as
/// a verified one.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Provenance {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub confidence: String,
    #[serde(default)]
    pub verified: bool,
}

/// Authoring-time smoke verification metadata carried on a recipe.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RecipeVerification {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<VerifiedScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<StaleInfo>,
}

/// One environment scope where the smoke harness passed the lifecycle.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct VerifiedScope {
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub method_id: String,
    #[serde(default)]
    pub method_kind: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub verified_at: String,
}

impl VerifiedScope {
    pub fn label(&self) -> String {
        format!("{} / {} / {}", self.platform, self.image, self.method_kind)
    }
}

/// Nightly drift isolation marker: the recipe is kept in the catalog but
/// flagged stale so the UI can warn users until a later run passes again.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct StaleInfo {
    #[serde(default)]
    pub since: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_url: Option<String>,
}

impl Recipe {
    /// Smoke-verification labels shown in the app detail badge.
    pub fn verification_scopes(&self) -> Vec<String> {
        self.verification
            .as_ref()
            .map(|verification| {
                verification
                    .scopes
                    .iter()
                    .map(VerifiedScope::label)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Human-readable stale warning, if nightly drift isolated this recipe.
    pub fn verification_stale(&self) -> Option<String> {
        self.verification
            .as_ref()
            .and_then(|verification| verification.stale.as_ref())
            .map(|stale| {
                if stale.since.is_empty() {
                    format!("Smoke verification stale: {}", stale.reason)
                } else {
                    format!(
                        "Smoke verification stale since {}: {}",
                        stale.since, stale.reason
                    )
                }
            })
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Service {
    #[serde(default)]
    pub command: Vec<String>,
    /// Legacy HTTP health endpoint. New recipes should declare `health`.
    #[serde(default)]
    pub health_url: String,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_timeout_ms: Option<u64>,
    #[serde(default)]
    pub detach: DetachMode,
    #[serde(default)]
    pub stop: StopSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Provenance>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Uninstall {
    #[serde(default)]
    pub keep_paths: Vec<String>,
    #[serde(default)]
    pub remove_paths: Vec<String>,
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub native: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MethodSource {
    pub repo: Option<String>,
    #[serde(default)]
    pub asset: HashMap<String, String>,
    pub url: Option<String>,
    pub sha256: Option<String>,
    pub git: Option<String>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub build: Option<BuildSpec>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BuildSpec {
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub commands: Vec<Vec<String>>,
    pub prefix: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ImageSpec {
    pub image: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
    pub runtime: Option<String>,
    #[serde(default)]
    pub volumes: Vec<String>,
    #[serde(default)]
    pub ports: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    pub gpu: Option<String>,
    pub restart: Option<String>,
}

fn default_build_context() -> String {
    ".".to_string()
}

fn default_dockerfile() -> String {
    "Dockerfile".to_string()
}

fn default_compose_file() -> String {
    "compose.yaml".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ContainerBuildSpec {
    #[serde(default = "default_build_context")]
    pub context: String,
    #[serde(default = "default_dockerfile")]
    pub dockerfile: String,
    #[serde(default)]
    pub args: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ComposeSpec {
    #[serde(default = "default_compose_file")]
    pub file: String,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PackageSpec {
    pub manager: String,
    pub package: String,
    pub tap: Option<String>,
    pub version: Option<String>,
    /// Executable installed by the package, used as the default launch command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LanguageSpec {
    pub ecosystem: String,
    pub package: String,
    pub version: Option<String>,
    pub index: Option<String>,
    pub extra_index: Option<String>,
    pub manager: Option<String>,
    pub executable: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ScriptSpec {
    pub url: String,
    pub sha256: Option<String>,
    pub probe: Option<Vec<String>>,
    /// Interpreter used to run the downloaded script: sh, bash, pwsh, or cmd.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
}

/// Install scope for formats that support both user and system installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UniversalScope {
    User,
    System,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UniversalSpec {
    pub format: String,
    #[serde(rename = "ref")]
    pub reference: String,
    /// `user` or `system`; omitted keeps the installer's default scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<UniversalScope>,
    pub command: Option<Vec<String>>,
    /// Repository and asset template used to resolve the download at install
    /// time. When set, they take precedence over `reference`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeSource {
    pub url: String,
    pub sha256: String,
    pub imported_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredRecipe {
    recipe: Recipe,
    source: RecipeSource,
}

#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub recipe: Recipe,
    pub source: Option<RecipeSource>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipePreview {
    pub recipe: Recipe,
    pub source_url: String,
    pub sha256: String,
    /// Install methods the machine can auto-install, ordered by the user's
    /// tier priority. Empty until the command layer fills it in.
    #[serde(default)]
    pub method_options: Vec<MethodOption>,
    /// The platform of the machine running the import, e.g. `linux-x86_64`.
    pub platform: String,
    /// Whether this machine has an install method for the application.
    pub supported: bool,
    /// Every platform the repository publishes for, whether or not this
    /// machine can install it.
    pub detected_platforms: Vec<String>,
    /// Set when the repository does not look like installable software on this
    /// machine; the UI blocks the import and shows `hint`.
    pub unusable: bool,
    pub hint: Option<String>,
    pub conflict: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Describes why a candidate recipe cannot be used on `platform`, if it cannot.
struct Availability {
    supported: bool,
    detected_platforms: Vec<String>,
    unusable: bool,
    hint: Option<String>,
}

impl Availability {
    fn describe(recipe: &Recipe, platform: &str, analysis: &DraftAnalysis) -> Result<Self, String> {
        let (os, arch) = split_platform(platform)?;
        let supported = !recipe.methods.is_empty() && recipe.supports_platform(os, arch);
        let detected = if analysis.detected_platforms.is_empty() {
            recipe.platforms.clone()
        } else {
            analysis.detected_platforms.clone()
        };
        if supported {
            return Ok(Self {
                supported,
                detected_platforms: detected,
                unusable: false,
                hint: None,
            });
        }
        if recipe.methods.is_empty() {
            let hint = if !detected.is_empty() {
                format!(
                    "This project only publishes installers for {} and EasyAI can't install those automatically. It's probably not a runnable app; if you still need it, install it manually.",
                    summarize_platforms(&detected)
                )
            } else if analysis.installer_only {
                "The latest release only offers installer files (such as .deb, .rpm, .AppImage, .dmg or .exe), which EasyAI can't run automatically. Install the app manually, or add an install method to the recipe."
                    .to_string()
            } else if analysis.assets_present {
                // A release exists but nothing in it is runnable: data files,
                // checksums, catalogs. Saying "probably a library" here is
                // wrong and sends people looking for the wrong problem.
                "The latest release contains no runnable binaries, only data files, so EasyAI couldn't work out an install method. Check the release assets or add one to the recipe."
                    .to_string()
            } else {
                "No installable file was found. This repository is probably a library, a plugin, or not a runnable application. If it is an app, add an install method to the recipe."
                    .to_string()
            };
            return Ok(Self {
                supported,
                detected_platforms: detected,
                unusable: true,
                hint: Some(hint),
            });
        }
        let hint = if detected.is_empty() {
            format!("The recipe has no install method for {platform}. Add one for this platform before installing.")
        } else {
            format!(
                "This app only supports {}, not {platform}. Install it on a supported system, or add a method for this platform.",
                summarize_platforms(&detected)
            )
        };
        Ok(Self {
            supported,
            detected_platforms: detected,
            unusable: true,
            hint: Some(hint),
        })
    }
}

/// Groups platform ids by OS: `linux-x86_64, linux-aarch64, macos-aarch64`
/// becomes `linux, macos`.
fn summarize_platforms(platforms: &[String]) -> String {
    let mut systems: Vec<&str> = platforms
        .iter()
        .filter_map(|platform| platform.split_once('-').map(|(os, _)| os))
        .collect();
    systems.sort_unstable();
    systems.dedup();
    systems.join(", ")
}

fn category_satisfied(category: Category, usage: &Usage) -> bool {
    match category {
        Category::LlmRuntime => {
            usage
                .api
                .as_ref()
                .and_then(|api| api.base_url.as_ref())
                .is_some()
                || !usage.cli.is_empty()
        }
        Category::WebUi => usage.ui_url.is_some(),
        Category::ImageGeneration => {
            usage.ui_url.is_some()
                && usage
                    .notes
                    .as_ref()
                    .map(|notes| !notes.trim().is_empty())
                    .unwrap_or(false)
        }
        Category::CliTool => !usage.cli.is_empty(),
        Category::DesktopApp => usage.ui_url.is_some() || usage.website.is_some(),
    }
}

fn merge_api(defaults: Option<&ApiUsage>, overrides: Option<&ApiUsage>) -> Option<ApiUsage> {
    match (defaults, overrides) {
        (None, None) => None,
        (Some(defaults), None) => Some(defaults.clone()),
        (None, Some(overrides)) => Some(overrides.clone()),
        (Some(defaults), Some(overrides)) => Some(ApiUsage {
            base_url: overrides
                .base_url
                .clone()
                .or_else(|| defaults.base_url.clone()),
            openai_base_url: overrides
                .openai_base_url
                .clone()
                .or_else(|| defaults.openai_base_url.clone()),
            docs_url: overrides
                .docs_url
                .clone()
                .or_else(|| defaults.docs_url.clone()),
        }),
    }
}

impl Recipe {
    pub fn effective_usage(&self, method: &Method) -> Option<Usage> {
        Usage::merge(self.usage.as_ref(), method.usage.as_ref())
    }

    fn validate_category(&self) -> Result<(), String> {
        let Some(category) = self.category else {
            return Ok(());
        };
        let usages: Vec<Usage> = if self.methods.is_empty() {
            self.usage.iter().cloned().collect()
        } else {
            self.methods
                .iter()
                .filter_map(|method| self.effective_usage(method))
                .collect()
        };
        if usages
            .iter()
            .any(|usage| category_satisfied(category, usage))
        {
            return Ok(());
        }
        Err(format!(
            "Recipe '{}' category '{}' is missing required usage.",
            self.id,
            category.as_str()
        ))
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.legacy_install.is_some() {
            return Err(format!(
                "Recipe '{}' uses the old 'install' field; migrate it to 'methods'.",
                self.id
            ));
        }
        if self.legacy_service.is_some() || self.legacy_uninstall.is_some() {
            return Err(format!(
                "Recipe '{}' uses old top-level service/uninstall fields; move them into each method.",
                self.id
            ));
        }
        if self.id.trim().is_empty() {
            return Err("Recipe is missing an id.".to_string());
        }
        if !self
            .id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        {
            return Err(format!(
                "Recipe id '{}' contains unsupported characters.",
                self.id
            ));
        }
        if self.name.trim().is_empty() {
            return Err(format!("Recipe '{}' is missing a name.", self.id));
        }
        if !self.draft && self.platforms.is_empty() {
            return Err(format!(
                "Recipe '{}' does not declare any supported platforms.",
                self.id
            ));
        }
        if !self.draft && self.methods.is_empty() {
            return Err(format!(
                "Recipe '{}' declares no installation methods.",
                self.id
            ));
        }

        if !self.icon.trim().is_empty() && !self.icon.trim().starts_with("https://") {
            return Err(format!(
                "Recipe '{}' icon must be an https:// URL.",
                self.id
            ));
        }

        if let Some(usage) = &self.usage {
            usage.validate(&self.id)?;
        }

        let mut ids = HashSet::new();
        for method in &self.methods {
            method.validate(&self.id)?;
            if let Some(usage) = &method.usage {
                usage.validate(&self.id)?;
            }
            if let Some(usage) = self.effective_usage(method) {
                usage.validate(&self.id)?;
            }
            if !ids.insert(method.id.clone()) {
                return Err(format!(
                    "Recipe '{}' declares duplicate method id '{}'.",
                    self.id, method.id
                ));
            }
        }
        self.validate_category()?;
        Ok(())
    }

    pub fn method(&self, method_id: &str) -> Option<&Method> {
        self.methods.iter().find(|method| method.id == method_id)
    }

    pub fn default_method(&self) -> Option<&Method> {
        self.methods.iter().max_by_key(|method| method.prefer)
    }

    /// The tile background: the recipe's own icon when declared, otherwise the
    /// GitHub avatar of the repository the recipe came from.
    pub fn icon_url(&self, source_url: Option<&str>) -> Option<String> {
        let icon = self.icon.trim();
        if !icon.is_empty() {
            return Some(icon.to_string());
        }
        let owner = source_url.and_then(github_url_owner).or_else(|| {
            self.methods.iter().find_map(|method| {
                method
                    .source
                    .as_ref()
                    .and_then(|source| source.repo.as_deref())
                    .or_else(|| {
                        method
                            .version
                            .as_ref()
                            .and_then(|version| version.repo.as_deref())
                    })
                    .and_then(repo_slug_owner)
            })
        })?;
        Some(format!("https://github.com/{owner}.png?size=200"))
    }

    pub fn supports_platform(&self, os: &str, arch: &str) -> bool {
        self.methods
            .iter()
            .any(|method| method.when.matches_platform(os, arch))
    }

    pub fn validate_for_import(&self, platform: &str) -> Result<(), String> {
        self.validate()?;
        let (os, arch) = split_platform(platform)?;
        if !self.supports_platform(os, arch) {
            return Err(format!(
                "Recipe '{}' does not support this machine ({platform}).",
                self.id
            ));
        }
        for method in &self.methods {
            for command in method.all_commands() {
                for token in command {
                    let normalized = token.trim().to_ascii_lowercase();
                    if matches!(normalized.as_str(), "sudo" | "pkexec" | "doas") {
                        return Err(format!(
                            "Recipe '{}' method '{}' requires elevation ('{}'), which is not supported for imported recipes.",
                            self.id, method.id, token
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

impl Method {
    /// AppImages are installed as an executable file and can be launched
    /// directly without a separately configured start command.
    pub fn is_appimage(&self) -> bool {
        self.universal
            .as_ref()
            .is_some_and(|spec| spec.format == "appimage")
    }

    /// Start/Stop are only offered when the method has an explicit start
    /// contract. A bare executable in the install directory is not one.
    pub fn is_manageable(&self) -> bool {
        self.manageable.unwrap_or_else(|| {
            self.service.as_ref().is_some_and(|service| {
                !service.command.is_empty() || self.kind == MethodKind::Container
            })
        })
    }

    pub fn start_command(&self) -> Option<&Vec<String>> {
        self.service
            .as_ref()
            .filter(|_| self.is_manageable())
            .map(|service| &service.command)
            .filter(|command| !command.is_empty())
    }

    pub fn launch_command(&self) -> Option<&Vec<String>> {
        self.launch.as_ref().filter(|command| !command.is_empty())
    }

    pub fn package_executable(&self) -> Option<&String> {
        self.package
            .as_ref()
            .and_then(|package| package.executable.as_ref())
    }

    /// Legacy `health_url` recipes keep working; new recipes can declare any
    /// check type. A service with no check falls back to PID liveness.
    pub fn effective_health(&self) -> HealthCheck {
        let Some(service) = &self.service else {
            return HealthCheck::None;
        };
        if let Some(health) = &service.health {
            return health.clone();
        }
        if !service.health_url.trim().is_empty() {
            return HealthCheck::Http {
                url: service.health_url.clone(),
            };
        }
        if self.kind == MethodKind::Container {
            return HealthCheck::None;
        }
        HealthCheck::Process
    }

    pub fn ready_timeout_ms(&self) -> u64 {
        self.service
            .as_ref()
            .and_then(|service| service.ready_timeout_ms)
            .unwrap_or(10_000)
            .clamp(500, 120_000)
    }

    pub fn detach_mode(&self) -> DetachMode {
        self.service
            .as_ref()
            .map(|service| service.detach)
            .unwrap_or_default()
    }

    pub fn stop_spec(&self) -> &StopSpec {
        static DEFAULT: StopSpec = StopSpec::ProcessGroup;
        self.service
            .as_ref()
            .map(|service| &service.stop)
            .unwrap_or(&DEFAULT)
    }

    pub fn validate(&self, recipe_id: &str) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err(format!(
                "Recipe '{}' has a method without an id.",
                recipe_id
            ));
        }
        if !self
            .id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        {
            return Err(format!(
                "Recipe '{}' method id '{}' contains unsupported characters.",
                recipe_id, self.id
            ));
        }
        if !(0..=100).contains(&self.prefer) {
            return Err(format!(
                "Recipe '{}' method '{}' has prefer outside 0..=100.",
                recipe_id, self.id
            ));
        }
        let version = self.version.as_ref().ok_or_else(|| {
            format!(
                "Recipe '{}' method '{}' is missing a version source.",
                recipe_id, self.id
            )
        })?;
        if version.kind.trim().is_empty() {
            return Err(format!(
                "Recipe '{}' method '{}' has an empty version source type.",
                recipe_id, self.id
            ));
        }
        if self.is_manageable() {
            let service = self.service.as_ref().ok_or_else(|| {
                format!(
                    "Recipe '{}' method '{}' is manageable but has no service section.",
                    recipe_id, self.id
                )
            })?;
            if service.command.is_empty() && self.kind != MethodKind::Container {
                return Err(format!(
                    "Recipe '{}' method '{}' is missing a start command.",
                    recipe_id, self.id
                ));
            }
            let health = self.effective_health();
            health.validate(recipe_id, &self.id)?;
            if matches!(health, HealthCheck::None) {
                return Err(format!(
                    "Recipe '{}' method '{}' is missing a health check.",
                    recipe_id, self.id
                ));
            }
            if service.detach == DetachMode::Daemonize && !health.is_active() {
                return Err(format!(
                    "Recipe '{}' method '{}' daemonizes but has no active health check.",
                    recipe_id, self.id
                ));
            }
            if service.detach == DetachMode::Daemonize
                && matches!(self.stop_spec(), StopSpec::ProcessGroup)
            {
                return Err(format!(
                    "Recipe '{}' method '{}' daemonizes but has no stop command.",
                    recipe_id, self.id
                ));
            }
            if let StopSpec::Command { command } = self.stop_spec() {
                if command.is_empty() {
                    return Err(format!(
                        "Recipe '{}' method '{}' has an empty stop command.",
                        recipe_id, self.id
                    ));
                }
            }
        } else if self.service.is_some() {
            // An unmanageable method may still carry metadata, but anything it
            // declares must be well-formed.
            self.effective_health().validate(recipe_id, &self.id)?;
        }
        let uninstall = self.uninstall.as_ref().ok_or_else(|| {
            format!(
                "Recipe '{}' method '{}' is missing an uninstall section.",
                recipe_id, self.id
            )
        })?;
        let implicit_app_removal = matches!(
            self.kind,
            MethodKind::Release
                | MethodKind::Portable
                | MethodKind::Language
                | MethodKind::Script
                | MethodKind::Source
                | MethodKind::Vcs
        );
        if !uninstall.native
            && uninstall.remove_paths.is_empty()
            && uninstall.command.is_none()
            && !implicit_app_removal
        {
            return Err(format!(
                "Recipe '{}' method '{}' has no uninstall behavior.",
                recipe_id, self.id
            ));
        }
        if self.kind == MethodKind::Script
            && uninstall.command.is_none()
            && uninstall.remove_paths.is_empty()
        {
            return Err(format!(
                "Recipe '{}' method '{}' is an install script; declare uninstall.command or uninstall.remove_paths so files written outside the app directory can be cleaned up.",
                recipe_id, self.id
            ));
        }

        match self.kind {
            MethodKind::Release => {
                let source = self.kind_source(recipe_id)?;
                if source.repo.as_deref().unwrap_or("").is_empty() || source.asset.is_empty() {
                    return Err(format!(
                        "Recipe '{}' method '{}' needs a repo and asset map.",
                        recipe_id, self.id
                    ));
                }
            }
            MethodKind::Portable => {
                let source = self.kind_source(recipe_id)?;
                if source.url.is_none() && (source.repo.is_none() || source.asset.is_empty()) {
                    return Err(format!(
                        "Recipe '{}' method '{}' needs a portable URL or repo asset.",
                        recipe_id, self.id
                    ));
                }
            }
            MethodKind::Container => {
                if self.compose.is_some()
                    && (self.image.is_some() || self.container_build.is_some())
                {
                    return Err(format!(
                        "Recipe '{}' method '{}' cannot combine compose with an image or Docker build.",
                        recipe_id, self.id
                    ));
                }
                if let Some(compose) = &self.compose {
                    let source = self.kind_source(recipe_id)?;
                    if !is_safe_relative_path(&compose.file) {
                        return Err(format!(
                            "Recipe '{}' method '{}' has an unsafe compose file path '{}'.",
                            recipe_id, self.id, compose.file
                        ));
                    }
                    if source.git.as_deref().unwrap_or("").trim().is_empty()
                        || source.git_ref.as_deref().unwrap_or("").trim().is_empty()
                    {
                        return Err(format!(
                            "Recipe '{}' method '{}' needs a pinned source for Docker Compose.",
                            recipe_id, self.id
                        ));
                    }
                } else if let Some(build) = &self.container_build {
                    let image = self.image.as_ref().ok_or_else(|| {
                        format!(
                            "Recipe '{}' method '{}' is missing an image section.",
                            recipe_id, self.id
                        )
                    })?;
                    let source = self.kind_source(recipe_id)?;
                    if image.image.trim().is_empty()
                        || (image.tag.is_none() && image.digest.is_none())
                    {
                        return Err(format!(
                            "Recipe '{}' method '{}' needs an image and a tag or digest.",
                            recipe_id, self.id
                        ));
                    }
                    if !is_safe_relative_path(&build.context)
                        || !is_safe_relative_path(&build.dockerfile)
                    {
                        return Err(format!(
                            "Recipe '{}' method '{}' has an unsafe Docker build path.",
                            recipe_id, self.id
                        ));
                    }
                    if source.git.as_deref().unwrap_or("").trim().is_empty()
                        || source.git_ref.as_deref().unwrap_or("").trim().is_empty()
                    {
                        return Err(format!(
                            "Recipe '{}' method '{}' needs a pinned source for Dockerfile builds.",
                            recipe_id, self.id
                        ));
                    }
                } else {
                    let image = self.image.as_ref().ok_or_else(|| {
                        format!(
                            "Recipe '{}' method '{}' is missing an image section.",
                            recipe_id, self.id
                        )
                    })?;
                    if image.image.trim().is_empty()
                        || (image.tag.is_none() && image.digest.is_none())
                    {
                        return Err(format!(
                            "Recipe '{}' method '{}' needs an image and a tag or digest.",
                            recipe_id, self.id
                        ));
                    }
                }
            }
            MethodKind::PackageManager => {
                let package = self.package.as_ref().ok_or_else(|| {
                    format!(
                        "Recipe '{}' method '{}' is missing a package section.",
                        recipe_id, self.id
                    )
                })?;
                if package.manager.is_empty() || package.package.is_empty() {
                    return Err(format!(
                        "Recipe '{}' method '{}' needs a manager and package name.",
                        recipe_id, self.id
                    ));
                }
            }
            MethodKind::Language => {
                let language = self.language.as_ref().ok_or_else(|| {
                    format!(
                        "Recipe '{}' method '{}' is missing a language section.",
                        recipe_id, self.id
                    )
                })?;
                if language.ecosystem.is_empty() || language.package.is_empty() {
                    return Err(format!(
                        "Recipe '{}' method '{}' needs an ecosystem and package name.",
                        recipe_id, self.id
                    ));
                }
            }
            MethodKind::Script => {
                let script = self.script.as_ref().ok_or_else(|| {
                    format!(
                        "Recipe '{}' method '{}' is missing a script section.",
                        recipe_id, self.id
                    )
                })?;
                if !script.url.starts_with("https://") {
                    return Err(format!(
                        "Recipe '{}' method '{}' needs an https script URL.",
                        recipe_id, self.id
                    ));
                }
            }
            MethodKind::Source => {
                let source = self.kind_source(recipe_id)?;
                let build = source.build.as_ref().ok_or_else(|| {
                    format!(
                        "Recipe '{}' method '{}' is missing a build section.",
                        recipe_id, self.id
                    )
                })?;
                if source.git.is_none() || source.git_ref.is_none() || build.commands.is_empty() {
                    return Err(format!(
                        "Recipe '{}' method '{}' needs git, a pinned ref, and build commands.",
                        recipe_id, self.id
                    ));
                }
            }
            MethodKind::Vcs => {
                let source = self.kind_source(recipe_id)?;
                if source.git.is_none() || source.git_ref.is_none() {
                    return Err(format!(
                        "Recipe '{}' method '{}' needs git and a pinned ref.",
                        recipe_id, self.id
                    ));
                }
                if self.language.is_none() && self.package.is_none() {
                    return Err(format!(
                        "Recipe '{}' method '{}' needs a language or package section.",
                        recipe_id, self.id
                    ));
                }
            }
            MethodKind::Universal => {
                let universal = self.universal.as_ref().ok_or_else(|| {
                    format!(
                        "Recipe '{}' method '{}' is missing a universal section.",
                        recipe_id, self.id
                    )
                })?;
                if universal.format.is_empty() || universal.reference.is_empty() {
                    return Err(format!(
                        "Recipe '{}' method '{}' needs a format and reference.",
                        recipe_id, self.id
                    ));
                }
            }
        }
        Ok(())
    }

    fn kind_source(&self, recipe_id: &str) -> Result<&MethodSource, String> {
        self.source.as_ref().ok_or_else(|| {
            format!(
                "Recipe '{}' method '{}' is missing a source section.",
                recipe_id, self.id
            )
        })
    }

    pub fn all_commands(&self) -> Vec<&Vec<String>> {
        let mut commands = Vec::new();
        if let Some(launch) = self.launch.as_ref().filter(|command| !command.is_empty()) {
            commands.push(launch);
        }
        if let Some(service) = &self.service {
            if !service.command.is_empty() {
                commands.push(&service.command);
            }
            match &service.health {
                Some(HealthCheck::Exec { command })
                | Some(HealthCheck::ExecOutput { command, .. }) => commands.push(command),
                _ => {}
            }
            if let StopSpec::Command { command } = &service.stop {
                commands.push(command);
            }
        }
        if let Some(uninstall) = &self.uninstall {
            if let Some(command) = &uninstall.command {
                commands.push(command);
            }
        }
        if let Some(source) = &self.source {
            if let Some(build) = &source.build {
                for command in &build.commands {
                    commands.push(command);
                }
            }
        }
        if let Some(script) = &self.script {
            if let Some(probe) = &script.probe {
                commands.push(probe);
            }
        }
        if let Some(universal) = &self.universal {
            if let Some(command) = universal
                .command
                .as_ref()
                .filter(|command| !command.is_empty())
            {
                commands.push(command);
            }
        }
        commands
    }
}

fn is_safe_relative_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path = Path::new(trimmed);
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

pub fn split_platform(platform: &str) -> Result<(&str, &str), String> {
    platform
        .split_once('-')
        .ok_or_else(|| format!("Unsupported platform '{platform}'."))
}

pub fn bundled() -> Result<Vec<Recipe>, String> {
    static CACHE: OnceLock<Result<Vec<Recipe>, String>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mut recipes = Vec::new();
            for raw in BUNDLED_RECIPES {
                let recipe: Recipe = serde_json::from_str(raw)
                    .map_err(|err| format!("Invalid bundled recipe: {err}"))?;
                recipe.validate()?;
                recipes.push(recipe);
            }
            Ok(recipes)
        })
        .clone()
}

pub fn entries(app_data: &Path) -> Result<Vec<CatalogEntry>, String> {
    let mut entries: Vec<CatalogEntry> = bundled()?
        .into_iter()
        .map(|recipe| CatalogEntry {
            recipe,
            source: None,
        })
        .collect();

    for directory in [imported_dir(app_data), community_dir(app_data)] {
        if !directory.is_dir() {
            continue;
        }
        let mut loaded = Vec::new();
        for item in fs::read_dir(&directory)
            .map_err(|err| format!("Failed to read the local catalog: {err}"))?
        {
            let path = item
                .map_err(|err| format!("Failed to read a local recipe: {err}"))?
                .path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(stored) = serde_json::from_str::<StoredRecipe>(&raw) else {
                continue;
            };
            if stored.recipe.validate().is_err() {
                continue;
            }
            if entries
                .iter()
                .any(|entry| entry.recipe.id == stored.recipe.id)
                || loaded
                    .iter()
                    .any(|entry: &CatalogEntry| entry.recipe.id == stored.recipe.id)
            {
                continue;
            }
            loaded.push(CatalogEntry {
                recipe: stored.recipe,
                source: Some(stored.source),
            });
        }
        loaded.sort_by(|left, right| {
            imported_at_secs(left)
                .cmp(&imported_at_secs(right))
                .then_with(|| left.recipe.id.cmp(&right.recipe.id))
        });
        entries.extend(loaded);
    }

    Ok(entries)
}

/// Import order key: the epoch seconds recorded when the recipe was imported.
/// Entries without a source (bundled recipes) are never sorted against imports.
fn imported_at_secs(entry: &CatalogEntry) -> u64 {
    entry
        .source
        .as_ref()
        .and_then(|source| source.imported_at.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

pub fn find(app_data: &Path, app_id: &str) -> Result<CatalogEntry, String> {
    entries(app_data)?
        .into_iter()
        .find(|entry| entry.recipe.id == app_id)
        .ok_or_else(|| format!("Unknown application '{app_id}'."))
}

pub fn preview_recipe(
    app_data: &Path,
    input: &str,
    app: Option<&dyn EventSink>,
) -> Result<RecipePreview, String> {
    let platform = crate::probe::current_platform_id()?;
    preview_recipe_for_platform(app_data, input, &platform, app)
}

/// Same as [`preview_recipe`], but for an explicit target platform. Authoring
/// tools use this to run the inference chain deterministically against fixtures
/// (ROADMAP Phase 2).
pub fn preview_recipe_for_platform(
    app_data: &Path,
    input: &str,
    platform: &str,
    app: Option<&dyn EventSink>,
) -> Result<RecipePreview, String> {
    preview_draft(app_data, input, platform, app)
}

/// Whether the archive usage inference would inspect for `platform` is small
/// enough to download. The inference picks the best matching archive and skips
/// anything over the 200 MiB inspection limit, so releases that only match an
/// oversized archive (for example a 190 MB electron tarball) are skipped here
/// instead of timing out mid-download.
fn inference_archive_inspectable(release: &crate::github::ReleaseInfo, platform: &str) -> bool {
    const MAX_INSPECT_BYTES: u64 = 200 * 1024 * 1024;
    let (os, arch) = platform.split_once('-').unwrap_or(("", ""));
    let os_tokens: &[&str] = match os {
        "linux" => &["linux"],
        "macos" => &["macos", "darwin", "osx"],
        "windows" => &["windows", "win64", "win32"],
        _ => &[],
    };
    let arch_tokens: &[&str] = match arch {
        "x86_64" => &["x86_64", "amd64", "x64"],
        "aarch64" => &["aarch64", "arm64"],
        _ => &[],
    };
    let mut best: Option<(i32, u64)> = None;
    for asset in &release.assets {
        let name = asset.name.to_ascii_lowercase();
        let rank = if name.ends_with(".zip") {
            5
        } else if name.ends_with(".tar.zst") {
            4
        } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            3
        } else if name.ends_with(".tar") {
            2
        } else {
            continue;
        };
        let other_os = ["linux", "macos", "darwin", "windows", "win64", "win32"]
            .iter()
            .any(|token| name.contains(token) && !os_tokens.contains(token));
        if other_os {
            continue;
        }
        // The inference only treats an archive as architecture-specific when
        // its name carries an arch token; otherwise it can match any platform.
        let has_arch_token = [
            "x86_64", "amd64", "x64", "aarch64", "arm64", "armhf", "armv7", "i386", "i686", "x86",
        ]
        .iter()
        .any(|token| name.contains(token));
        if has_arch_token && !arch_tokens.iter().any(|token| name.contains(token)) {
            continue;
        }
        let mut score = rank * 100;
        if os_tokens.iter().any(|token| name.contains(token)) {
            score += 1000;
        }
        if arch_tokens.iter().any(|token| name.contains(token)) {
            score += 500;
        }
        if best.map_or(true, |(current, _)| score > current) {
            best = Some((score, asset.size));
        }
    }
    best.is_some_and(|(_, size)| size > 0 && size <= MAX_INSPECT_BYTES)
}

fn preview_draft(
    app_data: &Path,
    input: &str,
    platform: &str,
    app: Option<&dyn EventSink>,
) -> Result<RecipePreview, String> {
    let (owner, repo_name) = github_repo_from_input(input)?;
    let repo = crate::github::repo_summary(&owner, &repo_name)?;
    let (release, release_error) = match crate::github::latest_release(&owner, &repo_name) {
        Ok(release) => (release, None),
        Err(err) => (None, Some(err)),
    };
    // When only the web fallback succeeded the asset sizes are unknown (0);
    // skip the archive inspection instead of downloading an unchecked file.
    let web_only = release
        .as_ref()
        .is_some_and(|release| release.assets.iter().any(|asset| asset.size == 0));
    let inference = release
        .as_ref()
        .filter(|release| !web_only && inference_archive_inspectable(release, platform))
        .map(|release| {
            crate::usage_infer::infer_release(
                &owner,
                &repo.name,
                repo.description.as_deref(),
                release,
                platform,
                app,
            )
        });
    let (recipe, mut warnings, analysis) =
        candidate_recipe_for_repo(&owner, &repo, release.as_ref(), inference.as_ref());
    if web_only {
        warnings.push(
            "Asset sizes could not be read from the GitHub API, so the preview was built from the release page and the archive contents were not inspected."
                .to_string(),
        );
    }
    if let Some(err) = release_error {
        warnings.push(format!(
            "Couldn't check the latest release on GitHub, so the preview may be missing version or download details. Try again later. ({err})"
        ));
    }
    let sha256 = sha256_hex(&draft_bytes(&recipe)?);
    let conflict = entries(app_data)?
        .iter()
        .any(|entry| entry.recipe.id == recipe.id);
    let availability = Availability::describe(&recipe, platform, &analysis)?;
    if conflict {
        warnings.push(format!(
            "This app is already in your catalog with the ID '{}', so it can't be added again. If you imported it before, remove that copy first; built-in apps can't be removed.",
            recipe.id
        ));
    }
    for warning in &warnings {
        log::info!(target: "catalog", "Recipe preview for {}: {warning}", repo.html_url);
    }

    Ok(RecipePreview {
        recipe,
        source_url: repo.html_url,
        sha256,
        method_options: Vec::new(),
        platform: platform.to_string(),
        supported: availability.supported,
        detected_platforms: availability.detected_platforms,
        unusable: availability.unusable,
        hint: availability.hint,
        conflict,
        warnings,
    })
}

fn import_draft(
    app_data: &Path,
    input: &str,
    expected_sha256: &str,
    method_id: Option<String>,
    app: Option<&dyn EventSink>,
) -> Result<CatalogEntry, String> {
    let (owner, repo_name) = github_repo_from_input(input)?;
    let repo = crate::github::repo_summary(&owner, &repo_name)?;
    let release = crate::github::latest_release(&owner, &repo_name)?;
    let platform = crate::probe::current_platform_id()?;
    // The preview skipped archive inspection when sizes were unknown; the
    // import must skip it too so the recipe checksum still matches.
    let web_only = release
        .as_ref()
        .is_some_and(|release| release.assets.iter().any(|asset| asset.size == 0));
    let inference = release
        .as_ref()
        .filter(|release| !web_only && inference_archive_inspectable(release, &platform))
        .map(|release| {
            crate::usage_infer::infer_release(
                &owner,
                &repo.name,
                repo.description.as_deref(),
                release,
                &platform,
                app,
            )
        });
    let (mut recipe, _, analysis) =
        candidate_recipe_for_repo(&owner, &repo, release.as_ref(), inference.as_ref());
    // Storing an invalid recipe would make it invisible: `entries` skips any
    // stored recipe that fails validation.
    recipe.validate()?;
    let sha256 = sha256_hex(&draft_bytes(&recipe)?);
    if sha256 != expected_sha256 {
        return Err("The repository changed since it was previewed. Preview it again.".to_string());
    }
    if entries(app_data)?
        .iter()
        .any(|entry| entry.recipe.id == recipe.id)
    {
        return Err(format!(
            "This app is already in your catalog with the ID '{}'. Remove the existing imported copy before importing it again.",
            recipe.id
        ));
    }
    let availability = Availability::describe(&recipe, &platform, &analysis)?;
    if availability.unusable {
        return Err(availability
            .hint
            .unwrap_or_else(|| format!("This repository cannot be installed on {platform}.")));
    }
    if let Some(id) = &method_id {
        if recipe.method(id).is_none() {
            return Err(format!("Unknown installation method '{id}'."));
        }
    }
    recipe.default_method_id = method_id;

    let source = RecipeSource {
        url: repo.html_url,
        sha256,
        imported_at: imported_at(),
    };
    store_imported(app_data, &recipe, &source)?;
    Ok(CatalogEntry {
        recipe,
        source: Some(source),
    })
}

pub fn import_recipe(
    app_data: &Path,
    input: &str,
    expected_sha256: &str,
    method_id: Option<String>,
    app: Option<&dyn EventSink>,
) -> Result<CatalogEntry, String> {
    if expected_sha256.trim().is_empty() {
        return Err("The recipe preview is missing its checksum. Preview it again.".to_string());
    }
    import_draft(app_data, input, expected_sha256, method_id, app)
}

pub fn update_imported_recipe(app_data: &Path, recipe: &Recipe) -> Result<CatalogEntry, String> {
    recipe.validate()?;
    let path = imported_path(app_data, &recipe.id);
    let raw = fs::read_to_string(&path)
        .map_err(|err| format!("Failed to read the imported recipe: {err}"))?;
    let stored: StoredRecipe = serde_json::from_str(&raw)
        .map_err(|err| format!("Failed to parse the imported recipe: {err}"))?;
    if stored.recipe.id != recipe.id {
        return Err("The imported recipe id does not match.".to_string());
    }
    let mut next = recipe.clone();
    if next.default_method_id.is_none() {
        next.default_method_id = stored.recipe.default_method_id;
    }
    store_imported(app_data, &next, &stored.source)?;
    Ok(CatalogEntry {
        recipe: next,
        source: Some(stored.source),
    })
}

pub fn parse_github_repo_url(input: &str) -> Option<(String, String)> {
    let url = reqwest::Url::parse(input).ok()?;
    github_repo_parts(&url)
}

/// Whether the recipe for this application was imported rather than bundled.
pub fn is_imported(app_data: &Path, app_id: &str) -> bool {
    imported_path(app_data, app_id).exists()
}

pub fn remove_recipe(app_data: &Path, app_id: &str) -> Result<(), String> {
    let path = imported_path(app_data, app_id);
    if !path.exists() {
        return Err(format!(
            "'{app_id}' is not an imported application and cannot be removed."
        ));
    }
    fs::remove_file(&path).map_err(|err| format!("Failed to remove the imported recipe: {err}"))
}

pub(crate) fn store_imported(
    app_data: &Path,
    recipe: &Recipe,
    source: &RecipeSource,
) -> Result<(), String> {
    let directory = imported_dir(app_data);
    fs::create_dir_all(&directory)
        .map_err(|err| format!("Failed to create the catalog directory: {err}"))?;
    let stored = StoredRecipe {
        recipe: recipe.clone(),
        source: source.clone(),
    };
    let content = serde_json::to_vec_pretty(&stored)
        .map_err(|err| format!("Failed to serialize the recipe: {err}"))?;
    let path = imported_path(app_data, &recipe.id);
    let temporary = directory.join(format!(".{}.tmp", recipe.id));
    fs::write(&temporary, content)
        .map_err(|err| format!("Failed to write the imported recipe: {err}"))?;
    fs::rename(&temporary, &path)
        .map_err(|err| format!("Failed to activate the imported recipe: {err}"))
}

fn imported_dir(app_data: &Path) -> PathBuf {
    app_data.join(IMPORT_SUBDIR)
}

pub(crate) fn community_dir(app_data: &Path) -> PathBuf {
    app_data.join(COMMUNITY_SUBDIR)
}

pub(crate) fn store_community_recipe(
    app_data: &Path,
    recipe: &Recipe,
    source: &RecipeSource,
) -> Result<(), String> {
    let directory = community_dir(app_data);
    fs::create_dir_all(&directory)
        .map_err(|err| format!("Failed to create the catalog directory: {err}"))?;
    let stored = StoredRecipe {
        recipe: recipe.clone(),
        source: source.clone(),
    };
    let content = serde_json::to_vec_pretty(&stored)
        .map_err(|err| format!("Failed to serialize the recipe: {err}"))?;
    let path = directory.join(format!("{}.json", recipe.id));
    let temporary = directory.join(format!(".{}.tmp", recipe.id));
    fs::write(&temporary, content)
        .map_err(|err| format!("Failed to write the community recipe: {err}"))?;
    fs::rename(&temporary, &path)
        .map_err(|err| format!("Failed to activate the community recipe: {err}"))
}

fn imported_path(app_data: &Path, app_id: &str) -> PathBuf {
    imported_dir(app_data).join(format!("{app_id}.json"))
}

/// A repository that distributes itself as an npm package.
///
/// Many projects publish binaries only through a registry, so their GitHub
/// releases carry no archives at all — paperclipai/paperclip ships a single
/// JSON file per release. Looking at `package.json` recovers those.
#[derive(Debug, Clone, PartialEq)]
struct NpmPackage {
    /// `name` from the manifest, which is what `npm install` takes. It often
    /// differs from the repository name.
    name: String,
    /// Primary `bin` entry, i.e. the command the package installs.
    executable: String,
    /// `engines.node`, kept verbatim for the requirements hint.
    node: Option<String>,
    /// Path of the manifest that matched, used in warnings.
    manifest: String,
    version: Option<String>,
}

/// Finds an installable npm package in the repository.
///
/// Monorepos keep the publishable manifest in a subdirectory and mark the root
/// `private`, so the root manifest alone is not enough. Candidates are probed
/// in order of likelihood and the first one that declares a `bin` wins.
fn probe_npm_package(owner: &str, repo: &crate::github::RepoSummary) -> Option<NpmPackage> {
    let branch = repo.default_branch.as_str();
    if branch.is_empty() {
        return None;
    }
    const CANDIDATES: [&str; 6] = [
        "package.json",
        "cli/package.json",
        "packages/cli/package.json",
        "server/package.json",
        "packages/server/package.json",
        "packages/core/package.json",
    ];
    for path in CANDIDATES {
        let Ok(text) = crate::github::repo_file(owner, &repo.name, branch, path) else {
            continue;
        };
        if let Some(package) = npm_package_from_manifest(&text, path) {
            return Some(package);
        }
    }
    // Monorepos often keep the app workspace under `apps/` or `packages/`
    // without a `cli`/`server`/`core` name. Look for any workspace manifest
    // that exposes a command or names the repository package.
    if let Some(paths) = crate::github::repo_manifest_paths(owner, &repo.name, branch) {
        let mut matched: Vec<NpmPackage> = paths
            .iter()
            .filter_map(|path| {
                let text = crate::github::repo_file(owner, &repo.name, branch, path).ok()?;
                npm_package_from_manifest(&text, path)
            })
            .collect();
        // Prefer the package whose directory mirrors the repository name;
        // otherwise keep the alphabetical order of the manifest paths.
        let repo_lower = repo.name.to_ascii_lowercase();
        matched.sort_by_key(|package| {
            let dir_matches = package
                .manifest
                .split('/')
                .nth(1)
                .is_some_and(|dir| dir.eq_ignore_ascii_case(&repo_lower));
            (!dir_matches, package.manifest.clone())
        });
        if let Some(package) = matched.into_iter().next() {
            return Some(package);
        }
    }
    None
}

/// Extracts the installable parts of a `package.json`.
///
/// `private: true` manifests are never published, so a `bin` there points at
/// a script that `npm install <name>` cannot fetch.
fn npm_package_from_manifest(text: &str, path: &str) -> Option<NpmPackage> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("private").and_then(|item| item.as_bool()) == Some(true) {
        return None;
    }
    let name = value.get("name").and_then(|item| item.as_str())?.trim();
    if name.is_empty() || name.starts_with('.') || name.starts_with('/') {
        return None;
    }
    let executable = npm_bin_name(value.get("bin")?, name)?;
    Some(NpmPackage {
        name: name.to_string(),
        executable,
        node: value
            .get("engines")
            .and_then(|engine| engine.get("node"))
            .and_then(|item| item.as_str())
            .map(str::to_string),
        manifest: path.to_string(),
        version: value
            .get("version")
            .and_then(|item| item.as_str())
            .map(str::to_string),
    })
}

/// Normalizes `bin` to the command name the package exposes.
///
/// `bin` is either a path string, in which case the command is the package
/// name, or a map whose keys are the command names. Scoped packages strip the
/// `@scope/` prefix because npm links the bare name.
fn npm_bin_name(bin: &serde_json::Value, package: &str) -> Option<String> {
    let candidate = match bin {
        serde_json::Value::String(_) => package.rsplit('/').next().unwrap_or(package),
        serde_json::Value::Object(entries) => entries.keys().next()?.as_str(),
        _ => return None,
    };
    let candidate = candidate.trim();
    if candidate.is_empty() {
        return None;
    }
    Some(candidate.to_string())
}

/// Operating systems an npm method covers. Node runs on every architecture, so
/// no arch filter is applied.
const NPM_PLATFORMS: [&str; 3] = ["linux", "macos", "windows"];

/// Stable channel identity used to merge install methods found by different
/// detectors (for example README and package.json).
pub(crate) fn method_dedupe_key(method: &Method) -> Option<String> {
    match method.kind {
        MethodKind::Language => {
            let language = method.language.as_ref()?;
            Some(format!(
                "language:{}:{}:{}",
                language.ecosystem,
                language.manager.as_deref().unwrap_or(""),
                language.package
            ))
        }
        MethodKind::PackageManager => {
            let package = method.package.as_ref()?;
            Some(format!(
                "package-manager:{}:{}",
                package.manager, package.package
            ))
        }
        MethodKind::Container => {
            if let Some(compose) = &method.compose {
                Some(format!("container:compose:{}", compose.file))
            } else if method.container_build.is_some() {
                Some("container:build".to_string())
            } else {
                method
                    .image
                    .as_ref()
                    .map(|image| format!("container:image:{}", image.image))
            }
        }
        MethodKind::Script => method
            .script
            .as_ref()
            .map(|script| format!("script:{}", script.url)),
        _ => None,
    }
}

/// Builds the npm install method.
///
/// `npm install --prefix <app>` puts the shim in `node_modules/.bin`, so the
/// recorded executable is that path rather than `<app>/bin`.
fn npm_method(package: &NpmPackage) -> Method {
    Method {
        id: "npm".to_string(),
        kind: MethodKind::Language,
        label: None,
        when: MethodWhen {
            os: NPM_PLATFORMS.iter().map(|os| os.to_string()).collect(),
            // Empty means "any architecture"; npm packages are not arch-specific.
            arch: Vec::new(),
            ..Default::default()
        },
        prefer: 70,
        advanced: false,
        elevation: false,
        version: Some(VersionSource {
            kind: "npm".to_string(),
            repo: None,
            command: None,
            package: Some(package.name.clone()),
            image: None,
        }),
        service: None,
        manageable: Some(false),
        launch: Some(vec![format!(
            "{{install_dir}}/node_modules/.bin/{}",
            package.executable
        )]),
        uninstall: Some(Uninstall {
            keep_paths: Vec::new(),
            remove_paths: Vec::new(),
            command: None,
            native: true,
        }),
        size: None,
        source: None,
        image: None,
        container_build: None,
        compose: None,
        package: None,
        language: Some(LanguageSpec {
            ecosystem: "npm".to_string(),
            package: package.name.clone(),
            version: None,
            index: None,
            extra_index: None,
            manager: Some("npm".to_string()),
            executable: Some(format!(
                "{{install_dir}}/node_modules/.bin/{}",
                package.executable
            )),
        }),
        script: None,
        universal: None,
        usage: None,
    }
}

/// Builds a candidate recipe from repository metadata and its latest release.
/// Without a usable archive the recipe stays a metadata-only draft.
///
/// Only the tests use this shortcut; the app builds candidates through
/// [`candidate_recipe_for_repo`], which also reads the README.
#[cfg(test)]
fn candidate_recipe(
    owner: &str,
    repo: &crate::github::RepoSummary,
    release: Option<&crate::github::ReleaseInfo>,
    inference: Option<&crate::usage_infer::Inference>,
) -> (Recipe, Vec<String>, DraftAnalysis) {
    candidate_recipe_with_readme(owner, repo, release, inference, None, &[], None)
}

/// Fetches README and repository path metadata defensively, then builds the
/// candidate recipe. README failures never fail the preview.
fn candidate_recipe_for_repo(
    owner: &str,
    repo: &crate::github::RepoSummary,
    release: Option<&crate::github::ReleaseInfo>,
    inference: Option<&crate::usage_infer::Inference>,
) -> (Recipe, Vec<String>, DraftAnalysis) {
    let mut readme_warnings = Vec::new();
    let readme = match crate::github::repo_readme(owner, &repo.name) {
        Ok(readme) => readme,
        Err(err) => {
            log::info!(
                target: "catalog",
                "Could not read README for {}/{}: {err}",
                owner,
                repo.name
            );
            readme_warnings.push(format!(
                "Couldn't read the repository README, so README-based install methods are unavailable. ({err})"
            ));
            None
        }
    };
    // Scope keyword checks to install sections: badges, feature descriptions
    // and documentation tables also mention docker/podman without shipping a
    // single runnable container command.
    let scope = readme
        .as_deref()
        .map(crate::readme_infer::install_scope)
        .unwrap_or_default();
    let lower_readme = scope.to_ascii_lowercase();
    let paths = if lower_readme.contains("docker") || lower_readme.contains("podman") {
        crate::github::repo_tree_paths(owner, &repo.name, &repo.default_branch)
    } else {
        Vec::new()
    };
    let git_ref = if lower_readme.contains("docker build")
        || lower_readme.contains("docker compose")
        || lower_readme.contains("docker-compose")
        || lower_readme.contains("podman build")
        || lower_readme.contains("podman compose")
    {
        crate::github::repo_commit_sha(owner, &repo.name, &repo.default_branch).or_else(|| {
            (!repo.default_branch.trim().is_empty()).then(|| repo.default_branch.clone())
        })
    } else {
        None
    };
    let (recipe, mut warnings, analysis) = candidate_recipe_with_readme(
        owner,
        repo,
        release,
        inference,
        readme.as_deref(),
        &paths,
        git_ref.as_deref(),
    );
    warnings.extend(readme_warnings);
    (recipe, warnings, analysis)
}

fn candidate_recipe_with_readme(
    owner: &str,
    repo: &crate::github::RepoSummary,
    release: Option<&crate::github::ReleaseInfo>,
    inference: Option<&crate::usage_infer::Inference>,
    readme: Option<&str>,
    paths: &[String],
    git_ref: Option<&str>,
) -> (Recipe, Vec<String>, DraftAnalysis) {
    let full_repo = format!("{owner}/{}", repo.name);
    let mut assets: Vec<ReleaseAssetChoice> = Vec::new();
    let mut method_platforms: BTreeSet<String> = BTreeSet::new();
    let mut detected: BTreeSet<String> = BTreeSet::new();
    let mut installer_only = false;
    if let Some(release) = release {
        for asset in &release.assets {
            // Platform evidence is independent of whether we can install the
            // asset: an extensionless binary still shows what the project ships.
            let platforms = platforms_for_asset(&asset.name);
            detected.extend(platforms.iter().cloned());
            let Some((rank, packaging)) = asset_rank(&asset.name) else {
                continue;
            };
            let installer_format = match packaging {
                Packaging::Archive => None,
                Packaging::Installer => installer_format(&asset.name),
            };
            if packaging == Packaging::Installer && installer_format.is_none() {
                // A native installer we cannot run automatically still tells
                // us which platforms the project publishes for.
                installer_only = true;
                continue;
            }
            let templated = versioned_asset(&asset.name, &release.tag_name);
            for platform in platforms {
                method_platforms.insert(platform.clone());
                assets.push(ReleaseAssetChoice {
                    platform,
                    rank,
                    asset: templated.clone(),
                    label: asset.name.clone(),
                    installer_format,
                });
            }
        }
    }

    assets.sort_by(|left, right| {
        left.platform
            .cmp(&right.platform)
            .then_with(|| left.rank.cmp(&right.rank))
            .then_with(|| left.label.cmp(&right.label))
    });
    let mut seen_ids: BTreeMap<String, usize> = BTreeMap::new();
    let mut methods: Vec<Method> = assets
        .iter()
        .map(|choice| {
            let (kind, suffix) = match choice.installer_format {
                Some(format) => (MethodKind::Universal, format.to_string()),
                None => (method_kind(&choice.label), archive_suffix(&choice.asset)),
            };
            let base = format!("{}-{}-{suffix}", kind.as_str(), choice.platform);
            let count = seen_ids.entry(base.clone()).or_insert(0);
            *count += 1;
            let id = if *count == 1 {
                base
            } else {
                format!("{base}-{count}")
            };
            match choice.installer_format {
                Some(format) => universal_method(&full_repo, choice, format, id),
                None => release_method(&full_repo, choice, id),
            }
        })
        .collect();
    let mut warnings = Vec::new();

    // README commands are an independent channel source. They can contribute
    // npm/npx, package-manager, Docker, Dockerfile and Compose methods even
    // when the release table already has downloadable assets.
    let mut readme_platforms: BTreeSet<String> = BTreeSet::new();
    let mut readme_count = 0usize;
    if let Some(readme) = readme {
        let readme_inference =
            crate::readme_infer::infer(owner, repo, Some(readme), paths, git_ref);
        warnings.extend(readme_inference.warnings);
        for method in readme_inference.methods {
            if let Some(key) = method_dedupe_key(&method) {
                if methods
                    .iter()
                    .any(|existing| method_dedupe_key(existing).as_deref() == Some(key.as_str()))
                {
                    continue;
                }
            }
            if method.when.os.is_empty() {
                readme_platforms
                    .extend(NPM_PLATFORMS.iter().map(|platform| (*platform).to_string()));
            } else {
                readme_platforms.extend(method.when.os.iter().cloned());
            }
            methods.push(method);
            readme_count += 1;
        }
        if readme_count > 0 {
            warnings.push(
                "Some install methods were inferred from the repository README. Review the selected method before installing."
                    .to_string(),
            );
        }
    }

    // Only consult the registry when the release and README have nothing
    // runnable. When they do, a second method would compete with a download
    // that is already known to work.
    let npm = if methods.is_empty() {
        probe_npm_package(owner, repo)
    } else {
        None
    };
    if let Some(package) = &npm {
        methods.push(npm_method(package));
    }
    if methods.is_empty() {
        warnings.push(
            "This project's latest release has no downloadable archive that EasyAI can install. It will be added without an install method, so you'll need to add one before it can be installed."
                .to_string(),
        );
        if installer_only {
            warnings.push(
                "The latest release only offers installer files (such as .deb, .rpm, .AppImage, .dmg or .exe), which EasyAI can't run automatically. Install the app manually, or add an install method to the recipe."
                    .to_string(),
            );
        }
    } else if let Some(package) = &npm {
        warnings.push(format!(
            "The release has no installable archive, so EasyAI guessed an npm install from {} (package '{}'). Check the install method before adding it.",
            package.manifest, package.name
        ));
        if let Some(version) = &package.version {
            warnings.push(format!(
                "The recipe's version is {version} from {}, while the installed version is read from the npm registry, so the two may differ.",
                package.manifest
            ));
        }
    }
    if let Some(node) = npm.as_ref().and_then(|package| package.node.as_deref()) {
        warnings.push(format!(
            "This npm package needs Node {node} or newer. Install or upgrade Node first, otherwise installation will fail."
        ));
    }

    let mut usage = repo.homepage.as_ref().map(|homepage| Usage {
        website: Some(homepage.clone()),
        ..Default::default()
    });
    if let Some(inference) = inference {
        if inference.launch.is_some() || !inference.cli.is_empty() || inference.category.is_some() {
            let usage = usage.get_or_insert_with(Usage::default);
            if let Some(launch) = &inference.launch {
                usage.launch = Some(launch.clone());
            }
            usage.cli = inference.cli.clone();
            usage.inferred = true;
            usage.source = Some(inference.source.clone());
            usage.confidence = Some(inference.confidence.clone());
        }
        warnings.extend(inference.warnings.clone());
    }
    // A category the generated usage cannot satisfy fails recipe validation,
    // which makes the stored entry silently disappear from the catalog. Only
    // keep the inferred category when the usage actually backs it up.
    let category = inference
        .and_then(|inference| inference.category)
        .filter(|category| {
            usage
                .as_ref()
                .is_some_and(|usage| category_satisfied(*category, usage))
        });

    let recipe = Recipe {
        id: draft_id(owner, &repo.name),
        name: repo.name.clone(),
        description: repo.description.clone().unwrap_or_default(),
        glyph: String::new(),
        color: String::new(),
        icon: repo.logo.clone().unwrap_or_default(),
        draft: methods.is_empty(),
        platforms: {
            let mut platforms = method_platforms;
            platforms.extend(readme_platforms);
            if methods.iter().any(|method| {
                method.kind == MethodKind::Language
                    && method
                        .language
                        .as_ref()
                        .is_some_and(|language| language.ecosystem == "npm")
            }) {
                // npm methods are architecture-agnostic; advertising only the
                // release platforms would claim less than they can install.
                platforms.extend(NPM_PLATFORMS.iter().map(|item| (*item).to_string()));
            }
            platforms.into_iter().collect()
        },
        category,
        methods,
        usage,
        default_method_id: None,
        legacy_install: None,
        legacy_service: None,
        legacy_uninstall: None,
        verification: None,
    };
    let analysis = DraftAnalysis {
        detected_platforms: detected.into_iter().collect(),
        installer_only,
        assets_present: release.is_some_and(|release| !release.assets.is_empty()),
    };
    (recipe, warnings, analysis)
}

/// What the release assets reveal beyond the generated recipe: every platform
/// the repository publishes for, and whether it only ships native installers.
#[derive(Debug, Clone, Default)]
struct DraftAnalysis {
    detected_platforms: Vec<String>,
    installer_only: bool,
    /// A release exists and carries at least one asset, none of which is
    /// runnable. Distinguishes "we looked and found data files" from "there was
    /// nothing to look at".
    assets_present: bool,
}

/// One downloadable archive from the latest release, before it becomes a
/// method. The same archive can target more than one platform.
struct ReleaseAssetChoice {
    platform: String,
    rank: u8,
    /// Download name with the concrete version replaced by `{version}`.
    asset: String,
    /// The asset name as published, used as the UI label.
    label: String,
    /// Universal install format for native assets we can install directly.
    installer_format: Option<&'static str>,
}

fn method_kind(asset_name: &str) -> MethodKind {
    if asset_name.to_ascii_lowercase().contains("portable") {
        MethodKind::Portable
    } else {
        MethodKind::Release
    }
}

fn archive_suffix(asset_name: &str) -> String {
    let lower = asset_name.to_ascii_lowercase();
    [
        (".tar.gz", "tar-gz"),
        (".tar.zst", "tar-zst"),
        (".tgz", "tgz"),
        (".zip", "zip"),
        (".7z", "7z"),
        (".tar", "tar"),
    ]
    .into_iter()
    .find(|(extension, _)| lower.ends_with(extension))
    .map(|(_, label)| label.to_string())
    .unwrap_or_else(|| "archive".to_string())
}

fn installer_format(asset_name: &str) -> Option<&'static str> {
    let lower = asset_name.to_ascii_lowercase();
    if lower.ends_with(".appimage") {
        Some("appimage")
    } else if lower.ends_with(".deb") {
        Some("deb")
    } else if lower.ends_with(".rpm") {
        Some("rpm")
    } else if lower.ends_with(".flatpak") {
        Some("flatpak")
    } else if lower.ends_with(".snap") {
        Some("snap")
    } else {
        None
    }
}

fn managers_for(format: &str) -> Vec<String> {
    match format {
        "deb" => vec!["apt-get".to_string()],
        "rpm" => vec!["dnf".to_string()],
        "flatpak" => vec!["flatpak".to_string()],
        "snap" => vec!["snap".to_string()],
        _ => Vec::new(),
    }
}

fn release_method(repo: &str, choice: &ReleaseAssetChoice, id: String) -> Method {
    let platform = choice.platform.as_str();
    let asset = choice.asset.as_str();
    let (os, arch) = platform.split_once('-').unwrap_or((platform, ""));
    Method {
        id,
        kind: method_kind(&choice.label),
        label: Some(choice.label.clone()),
        when: MethodWhen {
            os: vec![os.to_string()],
            arch: vec![arch.to_string()],
            ..Default::default()
        },
        prefer: 80 - i32::from(choice.rank),
        advanced: false,
        elevation: false,
        version: Some(VersionSource {
            kind: "github-release".to_string(),
            repo: Some(repo.to_string()),
            command: None,
            package: None,
            image: None,
        }),
        service: None,
        manageable: Some(false),
        launch: None,
        uninstall: Some(Uninstall {
            keep_paths: Vec::new(),
            remove_paths: Vec::new(),
            command: None,
            native: false,
        }),
        size: None,
        source: Some(MethodSource {
            repo: Some(repo.to_string()),
            asset: HashMap::from([(platform.to_string(), asset.to_string())]),
            url: None,
            sha256: None,
            git: None,
            git_ref: None,
            build: None,
        }),
        image: None,
        container_build: None,
        compose: None,
        package: None,
        language: None,
        script: None,
        universal: None,
        usage: None,
    }
}

fn universal_launch(format: &str, asset: &str) -> Option<Vec<String>> {
    match format {
        "snap" => snap_name_from_asset(asset).map(|name| vec!["snap".into(), "run".into(), name]),
        "flatpak" => {
            flatpak_app_id_from_asset(asset).map(|id| vec!["flatpak".into(), "run".into(), id])
        }
        _ => None,
    }
}

pub(crate) fn snap_name_from_asset(asset: &str) -> Option<String> {
    let stem = asset.strip_suffix(".snap")?;
    let (name, _) = stem.split_once('_')?;
    (!name.is_empty() && !name.contains('.')).then(|| name.to_string())
}

pub(crate) fn flatpak_app_id_from_asset(asset: &str) -> Option<String> {
    let stem = asset.strip_suffix(".flatpak")?;
    let candidate = stem.split_once('_').map(|(name, _)| name).unwrap_or(stem);
    (candidate.matches('.').count() >= 2 && !candidate.contains('-')).then(|| candidate.to_string())
}

fn universal_method(repo: &str, choice: &ReleaseAssetChoice, format: &str, id: String) -> Method {
    let platform = choice.platform.as_str();
    let asset = choice.asset.as_str();
    let (os, arch) = platform.split_once('-').unwrap_or((platform, ""));
    let elevation = matches!(format, "deb" | "rpm" | "snap");
    Method {
        id,
        kind: MethodKind::Universal,
        label: Some(choice.label.clone()),
        when: MethodWhen {
            os: vec![os.to_string()],
            arch: vec![arch.to_string()],
            manager: managers_for(format),
            ..Default::default()
        },
        prefer: 80 - i32::from(choice.rank),
        advanced: false,
        elevation,
        version: Some(VersionSource {
            kind: "github-release".to_string(),
            repo: Some(repo.to_string()),
            command: None,
            package: None,
            image: None,
        }),
        service: None,
        manageable: Some(false),
        launch: universal_launch(format, &choice.label),
        uninstall: Some(Uninstall {
            keep_paths: Vec::new(),
            remove_paths: if format == "appimage" {
                vec!["{app_dir}".to_string()]
            } else {
                Vec::new()
            },
            command: None,
            native: matches!(format, "deb" | "rpm" | "flatpak" | "snap"),
        }),
        size: None,
        source: Some(MethodSource {
            repo: Some(repo.to_string()),
            asset: HashMap::from([(platform.to_string(), asset.to_string())]),
            url: None,
            sha256: None,
            git: None,
            git_ref: None,
            build: None,
        }),
        image: None,
        container_build: None,
        compose: None,
        package: None,
        language: None,
        script: None,
        universal: Some(UniversalSpec {
            format: format.to_string(),
            reference: asset.to_string(),
            scope: match format {
                // A downloaded Flatpak bundle is installed into the user scope.
                "flatpak" => Some(UniversalScope::User),
                // Snap installs are system-wide and require elevation.
                "snap" => Some(UniversalScope::System),
                _ => None,
            },
            command: None,
            repo: Some(repo.to_string()),
            asset: Some(asset.to_string()),
        }),
        usage: None,
    }
}

/// How a release asset is packaged, which decides both its platform and
/// whether the release executor can extract it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Packaging {
    /// An archive the executor can unpack into an install directory.
    Archive,
    /// A native installer or package that needs the OS package handler.
    Installer,
}

/// Whether an asset is something a user could install, rather than a checksum,
/// signature, debug symbols, or a source tarball published alongside it.
fn is_distributable(lower: &str) -> bool {
    !(lower.ends_with(".sha256")
        || lower.contains("sha256sum")
        || lower.ends_with(".sig")
        || lower.ends_with(".asc")
        || lower.ends_with(".zsync")
        || lower.contains("delta")
        || lower.contains("sources")
        || lower.contains("-source")
        || lower.contains("_source")
        || lower.contains("symbols")
        || lower.contains("debug")
        || lower.contains("checksum"))
}

/// Downloadable release formats, best first. Archives rank before native
/// installers because they can be installed without elevation.
fn asset_rank(name: &str) -> Option<(u8, Packaging)> {
    let lower = name.to_ascii_lowercase();
    if !is_distributable(&lower) {
        return None;
    }
    let archive = if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        Some(0)
    } else if lower.ends_with(".tar.zst") {
        Some(1)
    } else if lower.ends_with(".zip") {
        Some(2)
    } else if lower.ends_with(".7z") {
        Some(3)
    } else if lower.ends_with(".tar") {
        Some(4)
    } else {
        None
    };
    if let Some(rank) = archive {
        return Some((rank, Packaging::Archive));
    }
    const INSTALLERS: [&str; 9] = [
        ".deb",
        ".rpm",
        ".appimage",
        ".snap",
        ".flatpak",
        ".exe",
        ".msi",
        ".dmg",
        ".pkg",
    ];
    INSTALLERS
        .iter()
        .any(|suffix| lower.ends_with(suffix))
        .then_some((5, Packaging::Installer))
}

/// The operating system an asset targets, when it can be determined from the
/// file name. Installer formats are decided by their extension first, so a
/// `.dmg` or a `.exe` needs no `macos`/`windows` token in its name.
fn asset_os(lower: &str) -> Option<&'static str> {
    const FORMATS: [(&str, &str); 11] = [
        (".deb", "linux"),
        (".rpm", "linux"),
        (".appimage", "linux"),
        (".snap", "linux"),
        (".flatpak", "linux"),
        (".exe", "windows"),
        (".msi", "windows"),
        (".msix", "windows"),
        (".dmg", "macos"),
        (".pkg", "macos"),
        (".app", "macos"),
    ];
    if let Some((_, os)) = FORMATS.iter().find(|(suffix, _)| lower.ends_with(suffix)) {
        return Some(os);
    }
    // Order matters: check macOS before Windows so "darwin" cannot be read as
    // a Windows marker.
    if has_token(lower, &["macos", "osx", "darwin", "apple", "mac"]) {
        return Some("macos");
    }
    if has_token(lower, &["linux", "gnu", "musl"]) {
        return Some("linux");
    }
    if has_token(
        lower,
        &["windows", "win32", "win64", "mingw", "msvc", "win"],
    ) {
        return Some("windows");
    }
    None
}

/// Architectures an asset targets. A macOS `universal` build covers both.
fn asset_archs(lower: &str) -> Vec<&'static str> {
    if has_token(lower, &["universal", "universal2"]) {
        return vec!["x86_64", "aarch64"];
    }
    if has_token(lower, &["aarch64", "arm64"]) {
        return vec!["aarch64"];
    }
    if has_token(
        lower,
        &["x86_64", "x86-64", "amd64", "x64", "i386", "i686", "x86"],
    ) {
        return vec!["x86_64"];
    }
    // Any other known architecture token means the asset does not target this
    // machine. The token check keeps names like "farm" from matching "arm".
    if has_token(
        lower,
        &[
            "riscv64",
            "riscv32",
            "riscv",
            "rv64",
            "rv32",
            "loongarch64",
            "loongarch32",
            "loongarch",
            "loong64",
            "ppc64le",
            "ppc64",
            "ppc32",
            "powerpc",
            "ppc",
            "s390x",
            "s390",
            "mips64el",
            "mips64",
            "mipsel",
            "mips",
            "armv8l",
            "armv7",
            "armv6",
            "armv5",
            "armhf",
            "armel",
            "aarch32",
            "arm",
            "wasm32",
            "wasm",
            "sparc64",
            "sparc",
            "ia64",
            "m68k",
            "sh4",
            "alpha",
            "386",
        ],
    ) {
        return Vec::new();
    }
    // An asset without an architecture token is treated as the common case.
    vec!["x86_64"]
}

/// Whether one of `tokens` appears as a standalone architecture marker.
fn has_token(lower: &str, tokens: &[&str]) -> bool {
    tokens.iter().any(|token| {
        lower.match_indices(token).any(|(index, _)| {
            let before = lower[..index].chars().next_back();
            let after = lower[index + token.len()..].chars().next();
            !before.is_some_and(|ch| ch.is_ascii_alphanumeric())
                && !after.is_some_and(|ch| ch.is_ascii_alphanumeric())
        })
    })
}

fn platforms_for_asset(name: &str) -> Vec<String> {
    let lower = name.to_ascii_lowercase();
    if !is_distributable(&lower) {
        return Vec::new();
    }
    let Some(os) = asset_os(&lower) else {
        return Vec::new();
    };
    asset_archs(&lower)
        .into_iter()
        .map(|arch| format!("{os}-{arch}"))
        .collect()
}

/// Replaces the concrete version in an asset name with the `{version}`
/// template the release executor expands at install time.
fn versioned_asset(name: &str, tag: &str) -> String {
    let version = tag.trim().trim_start_matches(['v', 'V']);
    if version.len() < 3 || !version.contains('.') {
        return name.to_string();
    }
    name.replace(version, "{version}")
}

/// A stable id for a draft: `owner-repo` lowercased and limited to the
/// characters allowed in recipe ids.
fn draft_id(owner: &str, name: &str) -> String {
    format!("{owner}-{name}")
        .to_lowercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

fn github_repo_from_input(input: &str) -> Result<(String, String), String> {
    let url = reqwest::Url::parse(input.trim())
        .map_err(|_| "Enter a valid GitHub repository URL.".to_string())?;
    github_repo_parts(&url).ok_or_else(|| "Enter a valid GitHub repository URL.".to_string())
}

fn draft_bytes(recipe: &Recipe) -> Result<Vec<u8>, String> {
    serde_json::to_vec(recipe).map_err(|err| format!("Failed to prepare the draft: {err}"))
}

pub(crate) fn imported_at() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string())
}

fn github_repo_parts(url: &reqwest::Url) -> Option<(String, String)> {
    if url.scheme() != "https" || url.host_str() != Some("github.com") {
        return None;
    }
    let segments: Vec<&str> = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() != 2 {
        return None;
    }
    let owner = segments[0];
    let repo = segments[1].strip_suffix(".git").unwrap_or(segments[1]);
    if !is_valid_github_name(owner) || !is_valid_github_name(repo) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

fn github_url_owner(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let owner = match url.host_str()? {
        "github.com" | "raw.githubusercontent.com" => url
            .path_segments()?
            .find(|segment| !segment.is_empty())?
            .to_string(),
        _ => return None,
    };
    is_valid_github_name(&owner).then_some(owner)
}

/// `owner/repo` as written in a recipe's `source` or `version` section.
fn repo_slug_owner(slug: &str) -> Option<String> {
    let (owner, repo) = slug.split_once('/')?;
    (is_valid_github_name(owner) && is_valid_github_name(repo)).then(|| owner.to_string())
}

fn is_valid_github_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::{
        entries, find, flatpak_app_id_from_asset, github_repo_parts, remove_recipe, sha256_hex,
        snap_name_from_asset, store_imported, Method, MethodKind, Recipe, RecipeSource,
        UniversalScope,
    };

    #[test]
    fn derives_launch_commands_from_bundle_names() {
        assert_eq!(
            snap_name_from_asset("demo_1.0_amd64.snap").as_deref(),
            Some("demo")
        );
        assert!(snap_name_from_asset("demo-1.0-linux-x86_64.snap").is_none());
        assert_eq!(
            flatpak_app_id_from_asset("org.example.App.flatpak").as_deref(),
            Some("org.example.App")
        );
        assert_eq!(
            flatpak_app_id_from_asset("org.example.App_x86_64.flatpak").as_deref(),
            Some("org.example.App")
        );
        assert!(flatpak_app_id_from_asset("demo-1.0-linux-x86_64.flatpak").is_none());
    }

    fn base_recipe() -> Value {
        json!({
            "id": "demo",
            "name": "Demo",
            "platforms": ["linux-x86_64"],
            "methods": [{
                "id": "release",
                "kind": "release",
                "when": { "os": ["linux"], "arch": ["x86_64"] },
                "prefer": 80,
                "source": {
                    "repo": "owner/repo",
                    "asset": { "linux-x86_64": "demo.tar.gz" }
                },
                "version": { "type": "github-release", "repo": "owner/repo" },
                "service": {
                    "command": ["{install_dir}/bin/demo", "serve"],
                    "health_url": "http://127.0.0.1:9999/health"
                },
                "uninstall": { "keep_paths": [] }
            }]
        })
    }

    fn parse(value: Value) -> Recipe {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn bundled_recipe_loads_and_validates() {
        let recipes = super::bundled().unwrap();
        assert!(recipes.len() >= 51);
        let ollama = recipes.iter().find(|recipe| recipe.id == "ollama").unwrap();
        assert!(ollama.methods.iter().any(|m| m.kind == MethodKind::Release));
        assert!(ollama
            .methods
            .iter()
            .any(|m| m.kind == MethodKind::Container));
        assert_eq!(
            ollama.icon_url(None).as_deref(),
            Some("https://github.com/ollama.png?size=200")
        );
        let usage = ollama.usage.as_ref().unwrap();
        assert!(usage.declares("http://127.0.0.1:11434"));
        assert!(usage.declares("http://127.0.0.1:11434/v1"));
        assert_eq!(usage.cli.len(), 3);
        assert_eq!(ollama.category, Some(super::Category::LlmRuntime));
        let container = ollama.method("container").unwrap();
        let container_usage = ollama.effective_usage(container).unwrap();
        assert!(container_usage.cli.is_empty());
        assert_eq!(
            container_usage.api.unwrap().base_url.as_deref(),
            Some("http://127.0.0.1:11434")
        );
    }

    #[test]
    fn valid_recipe_passes() {
        let recipe = parse(base_recipe());
        assert!(recipe.validate().is_ok());
        assert_eq!(recipe.methods.len(), 1);
    }

    #[test]
    fn legacy_health_url_is_still_a_valid_start_contract() {
        let recipe = parse(base_recipe());
        assert!(recipe.validate().is_ok());
        let method = &recipe.methods[0];
        assert!(method.is_manageable());
        assert_eq!(
            method.effective_health(),
            super::HealthCheck::Http {
                url: "http://127.0.0.1:9999/health".to_string()
            }
        );
    }

    #[test]
    fn generic_health_checks_are_supported() {
        let valid = [
            json!({"type": "exec", "command": ["demo", "status"]}),
            json!({"type": "exec_output", "command": ["demo", "status"], "contains": "running"}),
            json!({"type": "port", "port": 8080}),
            json!({"type": "process"}),
        ];
        for health in valid {
            let mut value = base_recipe();
            value["methods"][0]["service"] = json!({
                "command": ["demo", "serve"],
                "health": health
            });
            assert!(parse(value).validate().is_ok());
        }
        let invalid = [
            json!({"type": "http", "url": "ftp://example.com"}),
            json!({"type": "exec", "command": []}),
            json!({"type": "port", "port": 0}),
        ];
        for health in invalid {
            let mut value = base_recipe();
            value["methods"][0]["service"] = json!({
                "command": ["demo", "serve"],
                "health": health
            });
            assert!(parse(value).validate().is_err());
        }
    }

    #[test]
    fn start_contracts_are_explicit() {
        // No service and no override: legal, but not manageable.
        let mut value = base_recipe();
        value["methods"][0]["service"] = Value::Null;
        value["methods"][0]["manageable"] = json!(false);
        let recipe = parse(value);
        assert!(recipe.validate().is_ok());
        assert!(!recipe.methods[0].is_manageable());
        assert!(recipe.methods[0].start_command().is_none());

        // Declaring a manageable method without a start command is rejected.
        let mut value = base_recipe();
        value["methods"][0]["manageable"] = json!(true);
        value["methods"][0]["service"] = json!({
            "command": [],
            "health": {"type": "process"}
        });
        assert!(parse(value)
            .validate()
            .unwrap_err()
            .contains("missing a start command"));

        // A daemonizing command needs an active health check to be tracked.
        let mut value = base_recipe();
        value["methods"][0]["service"] = json!({
            "command": ["demo", "daemon", "start"],
            "detach": "daemonize",
            "health": {"type": "process"}
        });
        assert!(parse(value)
            .validate()
            .unwrap_err()
            .contains("active health check"));
    }

    #[test]
    fn draft_recipe_validates_without_methods_or_platforms() {
        let draft = parse(json!({
            "id": "owner-repo",
            "name": "repo",
            "draft": true
        }));
        assert!(draft.validate().is_ok());
        assert_eq!(
            draft
                .icon_url(Some("https://github.com/owner/repo"))
                .as_deref(),
            Some("https://github.com/owner.png?size=200")
        );

        let regular = parse(json!({ "id": "owner-repo", "name": "repo" }));
        assert!(regular.validate().is_err());
    }

    #[test]
    fn draft_ids_are_lowercase_and_url_safe() {
        assert_eq!(
            super::draft_id("Tangency-Labs", "Solid.Craft"),
            "tangency-labs-solid-craft"
        );
    }

    #[test]
    fn asset_rank_skips_deltas_and_sources() {
        assert!(super::asset_rank("BeefTV-v2.1.2-linux-amd64.zip").is_some());
        assert!(super::asset_rank("BeefTV-v2.1.2-linux-amd64-from-v2.1.1.delta.zip").is_none());
        assert!(super::asset_rank("BeefTV-v2.1.2-ffprobe-darwin-amd64-sources.tar.gz").is_none());
        assert!(super::asset_rank("app-linux-amd64.sha256").is_none());
    }

    #[test]
    fn installer_formats_decide_the_platform() {
        // A `.dmg` or `.exe` needs no platform token in its name.
        assert_eq!(
            super::platforms_for_asset("SolidCraft-0.27.1.dmg"),
            vec!["macos-x86_64"]
        );
        assert_eq!(
            super::platforms_for_asset("SolidCraft-Setup.exe"),
            vec!["windows-x86_64"]
        );
        assert_eq!(
            super::platforms_for_asset("solidcraft_0.27.1_amd64.deb"),
            vec!["linux-x86_64"]
        );
        assert_eq!(
            super::platforms_for_asset("SolidCraft-0.27.1.AppImage"),
            vec!["linux-x86_64"]
        );
        assert_eq!(
            super::platforms_for_asset("SolidCraft-0.27.1-aarch64.dmg"),
            vec!["macos-aarch64"]
        );
        assert_eq!(
            super::platforms_for_asset("SolidCraft-0.27.1-macos-universal.dmg"),
            vec!["macos-x86_64", "macos-aarch64"]
        );
        // Sources, checksums, and unrelated files carry no platform.
        assert!(super::platforms_for_asset("SHA256SUMS.txt").is_empty());
        assert!(super::platforms_for_asset("app-linux-amd64.sha256").is_empty());
        // armv7 is outside the supported platforms.
        assert!(super::platforms_for_asset("app-linux-armv7.tar.gz").is_empty());
        assert!(super::platforms_for_asset("app-linux-riscv64.tar.gz").is_empty());
        assert!(super::platforms_for_asset("app-linux-riscv64.deb").is_empty());
        assert!(super::platforms_for_asset("app-linux-loongarch64.tar.gz").is_empty());
        assert!(super::platforms_for_asset("app-linux-ppc64le.rpm").is_empty());
        assert!(super::platforms_for_asset("app-linux-s390x.tar.gz").is_empty());
        assert!(super::platforms_for_asset("app-linux-mips64el.tar.gz").is_empty());
        // Only a name with no architecture marker falls back to x86_64; an
        // unrelated word containing "arm" must not be treated as an ARM build.
        assert_eq!(
            super::platforms_for_asset("farm-tool-linux.tar.gz"),
            vec!["linux-x86_64"]
        );
        // Common short OS markers are handled the same way.
        assert_eq!(
            super::platforms_for_asset("demo-mac-universal.zip"),
            vec!["macos-x86_64", "macos-aarch64"]
        );
        assert_eq!(
            super::platforms_for_asset("demo-win-x64.zip"),
            vec!["windows-x86_64"]
        );
        assert_eq!(
            super::platforms_for_asset("demo-darwin-amd64.tar.gz"),
            vec!["macos-x86_64"]
        );
    }

    #[test]
    fn installer_only_release_is_reported_as_unusable() {
        let repo = crate::github::RepoSummary {
            name: "solidcraft".to_string(),
            html_url: "https://github.com/tangency-labs/solidcraft".to_string(),
            description: Some("CAD".to_string()),
            homepage: None,
            logo: None,
            default_branch: "main".to_string(),
        };
        let release = crate::github::ReleaseInfo {
            tag_name: "v1.0.0".to_string(),
            assets: vec![crate::github::ReleaseAsset {
                name: "SolidCraft-1.0.0.dmg".to_string(),
                size: 0,
            }],
        };
        let (recipe, _, analysis) =
            super::candidate_recipe("tangency-labs", &repo, Some(&release), None);
        assert!(recipe.draft);
        assert!(analysis.installer_only);
        assert_eq!(analysis.detected_platforms, vec!["macos-x86_64"]);

        let availability =
            super::Availability::describe(&recipe, "linux-x86_64", &analysis).unwrap();
        assert!(!availability.supported);
        assert!(availability.unusable);
        assert!(
            availability.hint.unwrap().contains("macos"),
            "the hint should name the platforms the release publishes for"
        );
    }

    #[test]
    fn npm_manifest_with_string_bin_uses_the_package_name() {
        let package = super::npm_package_from_manifest(
            r#"{"name":"paperclipai","bin":"dist/index.js","engines":{"node":">=24.11.0"}}"#,
            "cli/package.json",
        )
        .unwrap();
        assert_eq!(package.name, "paperclipai");
        assert_eq!(package.executable, "paperclipai");
        assert_eq!(package.node.as_deref(), Some(">=24.11.0"));
        assert_eq!(package.manifest, "cli/package.json");
    }

    #[test]
    fn scoped_package_bin_strips_the_scope() {
        let package = super::npm_package_from_manifest(
            r#"{"name":"@acme/tool","bin":"bin/run.js"}"#,
            "package.json",
        )
        .unwrap();
        assert_eq!(package.executable, "tool");
    }

    #[test]
    fn bin_map_takes_the_first_command() {
        let package = super::npm_package_from_manifest(
            r#"{"name":"tool","bin":{"tool":"a.js","tool-helper":"b.js"}}"#,
            "package.json",
        )
        .unwrap();
        assert_eq!(package.executable, "tool");
    }

    #[test]
    fn private_manifest_is_not_installable() {
        // The root manifest of a monorepo is private and carries no `bin`; the
        // published package lives in a subdirectory. Treating the root as
        // installable would produce `npm install <repo name>` and fail.
        assert!(super::npm_package_from_manifest(
            r#"{"name":"paperclip","private":true,"packageManager":"pnpm@9"}"#,
            "package.json",
        )
        .is_none());
    }

    #[test]
    fn manifest_without_bin_is_not_installable() {
        assert!(super::npm_package_from_manifest(
            r#"{"name":"some-library","main":"index.js"}"#,
            "package.json",
        )
        .is_none());
    }

    #[test]
    fn npm_method_records_the_dot_bin_path_and_targets_t1() {
        let package = super::NpmPackage {
            name: "paperclipai".to_string(),
            executable: "paperclipai".to_string(),
            node: None,
            manifest: "cli/package.json".to_string(),
            version: None,
        };
        let method = super::npm_method(&package);
        let language = method.language.as_ref().unwrap();
        assert_eq!(language.ecosystem, "npm");
        assert_eq!(language.package, "paperclipai");
        // `npm install --prefix` links the shim into node_modules/.bin, not bin/.
        assert_eq!(
            language.executable.as_deref(),
            Some("{install_dir}/node_modules/.bin/paperclipai")
        );
        // npm is a user-level language-ecosystem channel, which maps to T1.
        assert_eq!(crate::resolve::tier_for(&method), "T1");
        assert!(method.when.matches_platform("linux", "aarch64"));
        assert!(method.when.matches_platform("macos", "x86_64"));
    }

    #[test]
    fn data_only_release_reports_data_files_instead_of_a_library() {
        // paperclipai/paperclip ships a single JSON file per release. The old
        // hint told users the repository was probably a library.
        let recipe = parse(json!({
            "id": "owner-repo",
            "name": "repo",
            "draft": true
        }));
        let analysis = super::DraftAnalysis {
            assets_present: true,
            ..Default::default()
        };
        let hint = super::Availability::describe(&recipe, "linux-x86_64", &analysis)
            .unwrap()
            .hint
            .unwrap();
        assert!(hint.contains("data files"), "{hint}");
        assert!(!hint.contains("library"), "{hint}");
    }

    #[test]
    fn repository_without_assets_is_unusable() {
        let recipe = parse(json!({
            "id": "owner-repo",
            "name": "repo",
            "draft": true
        }));
        let availability = super::Availability::describe(
            &recipe,
            "linux-x86_64",
            &super::DraftAnalysis::default(),
        )
        .unwrap();
        assert!(availability.unusable);
        assert!(availability.detected_platforms.is_empty());
    }

    #[test]
    fn supported_recipe_is_usable() {
        let recipe = parse(base_recipe());
        let availability = super::Availability::describe(
            &recipe,
            "linux-x86_64",
            &super::DraftAnalysis::default(),
        )
        .unwrap();
        assert!(availability.supported);
        assert!(!availability.unusable);
        assert!(availability.hint.is_none());
    }

    #[test]
    fn other_platform_recipe_reports_a_hint() {
        let recipe = parse(base_recipe());
        let availability = super::Availability::describe(
            &recipe,
            "macos-aarch64",
            &super::DraftAnalysis::default(),
        )
        .unwrap();
        assert!(!availability.supported);
        assert!(availability.unusable);
        assert!(availability.hint.unwrap().contains("linux"));
    }

    #[test]
    fn candidate_recipe_infers_release_methods_from_assets() {
        let repo = crate::github::RepoSummary {
            name: "solidcraft".to_string(),
            html_url: "https://github.com/tangency-labs/solidcraft".to_string(),
            description: Some("CAD".to_string()),
            homepage: Some("https://solidcraft.example".to_string()),
            logo: Some(
                "https://raw.githubusercontent.com/tangency-labs/solidcraft/main/assets/app-icon.png"
                    .to_string(),
            ),
            default_branch: "main".to_string(),
        };
        let asset = |name: &str| crate::github::ReleaseAsset {
            name: name.to_string(),
            size: 0,
        };
        let release = crate::github::ReleaseInfo {
            tag_name: "v0.27.1".to_string(),
            assets: vec![
                asset("solidcraft-0.27.1-linux-x86_64.tar.gz"),
                asset("solidcraft-0.27.1-linux-aarch64.tar.gz"),
                asset("solidcraft-0.27.1-macos-universal.dmg"),
                asset("SHA256SUMS.txt"),
            ],
        };

        let (recipe, _, analysis) =
            super::candidate_recipe("tangency-labs", &repo, Some(&release), None);
        assert!(!recipe.draft);
        assert_eq!(recipe.id, "tangency-labs-solidcraft");
        assert_eq!(recipe.platforms, vec!["linux-aarch64", "linux-x86_64"]);
        assert_eq!(recipe.methods.len(), 2);
        let method = recipe
            .methods
            .iter()
            .find(|method| method.id == "release-linux-x86_64-tar-gz")
            .unwrap();
        assert_eq!(method.kind, MethodKind::Release);
        assert_eq!(
            method.label.as_deref(),
            Some("solidcraft-0.27.1-linux-x86_64.tar.gz")
        );
        assert_eq!(
            method.source.as_ref().unwrap().asset["linux-x86_64"],
            "solidcraft-{version}-linux-x86_64.tar.gz"
        );
        // The macOS asset is a native installer: it counts as platform evidence
        // but does not produce an install method this version can execute.
        assert_eq!(
            analysis.detected_platforms,
            vec![
                "linux-aarch64",
                "linux-x86_64",
                "macos-aarch64",
                "macos-x86_64"
            ]
        );
        assert!(analysis.installer_only);
        assert!(recipe.validate().is_ok());
    }

    #[test]
    fn extensionless_binaries_still_report_their_platform() {
        let repo = crate::github::RepoSummary {
            name: "magpie".to_string(),
            html_url: "https://github.com/yetone/magpie".to_string(),
            description: None,
            homepage: None,
            logo: None,
            default_branch: "main".to_string(),
        };
        let asset = |name: &str| crate::github::ReleaseAsset {
            name: name.to_string(),
            size: 0,
        };
        let release = crate::github::ReleaseInfo {
            tag_name: "v0.1.7942".to_string(),
            assets: vec![
                asset("magpie-linux-amd64"),
                asset("magpie-darwin-amd64.zip"),
                asset("magpie-windows-amd64.exe"),
            ],
        };

        let (recipe, _, analysis) = super::candidate_recipe("yetone", &repo, Some(&release), None);
        assert_eq!(
            analysis.detected_platforms,
            vec!["linux-x86_64", "macos-x86_64", "windows-x86_64"]
        );
        // Only the archive can be installed by the release executor.
        assert_eq!(recipe.methods.len(), 1);
        assert!(recipe.validate().is_ok());
    }

    #[test]
    fn readme_install_script_supports_linux() {
        let repo = crate::github::RepoSummary {
            name: "magpie".to_string(),
            html_url: "https://github.com/yetone/magpie".to_string(),
            description: None,
            homepage: None,
            logo: None,
            default_branch: "main".to_string(),
        };
        let release = crate::github::ReleaseInfo {
            tag_name: "v0.1.7942".to_string(),
            assets: vec![crate::github::ReleaseAsset {
                name: "magpie-linux-amd64".to_string(),
                size: 0,
            }],
        };
        let readme = "```sh\ncurl -fsSL https://usemagpie.ai/install.sh | sh\n```\n";

        let (recipe, _, analysis) = super::candidate_recipe_with_readme(
            "yetone",
            &repo,
            Some(&release),
            None,
            Some(readme),
            &[],
            None,
        );
        assert!(recipe.supports_platform("linux", "x86_64"));
        assert_eq!(recipe.methods.len(), 1);
        assert_eq!(recipe.methods[0].kind, MethodKind::Script);
        if let Err(error) = recipe.validate() {
            panic!("recipe should validate: {error}");
        }
        let availability =
            super::Availability::describe(&recipe, "linux-x86_64", &analysis).unwrap();
        assert!(availability.supported);
        assert!(!availability.unusable);
        assert!(availability.hint.is_none());
    }

    #[test]
    fn candidate_recipe_keeps_each_archive_and_marks_portable_assets() {
        let repo = crate::github::RepoSummary {
            name: "craft-anything".to_string(),
            html_url: "https://github.com/storytold/craft-anything".to_string(),
            description: None,
            homepage: None,
            logo: None,
            default_branch: "main".to_string(),
        };
        let asset = |name: &str| crate::github::ReleaseAsset {
            name: name.to_string(),
            size: 0,
        };
        let release = crate::github::ReleaseInfo {
            tag_name: "v0.6.1".to_string(),
            assets: vec![
                asset("craft-anything-0.6.1-linux-x86_64.tar.gz"),
                asset("craft-anything-0.6.1-linux-x86_64.pkg.tar.zst"),
                asset("craft-anything-0.6.1-linux-x86_64.AppImage"),
                asset("craft-anything-0.6.1-windows-x64-portable.zip"),
                asset("craft-anything-0.6.1-windows-x64.msi"),
            ],
        };

        let (recipe, _, _) = super::candidate_recipe("storytold", &repo, Some(&release), None);
        assert_eq!(recipe.methods.len(), 4);
        if let Err(error) = recipe.validate() {
            panic!("recipe should validate: {error}");
        }
        let linux: Vec<&Method> = recipe
            .methods
            .iter()
            .filter(|method| method.when.os == ["linux"] && method.when.arch == ["x86_64"])
            .collect();
        assert_eq!(linux.len(), 3);
        assert!(linux
            .iter()
            .filter(|method| method.kind == MethodKind::Release)
            .all(|method| method
                .label
                .as_deref()
                .is_some_and(|label| !label.contains("{version}"))));
        let appimage = linux
            .iter()
            .find(|method| method.kind == MethodKind::Universal)
            .unwrap();
        assert_eq!(
            appimage.universal.as_ref().map(|spec| spec.format.as_str()),
            Some("appimage")
        );
        let portable = recipe
            .methods
            .iter()
            .find(|method| method.when.os == ["windows"])
            .unwrap();
        assert_eq!(portable.kind, MethodKind::Portable);
        assert_eq!(
            portable.label.as_deref(),
            Some("craft-anything-0.6.1-windows-x64-portable.zip")
        );
    }

    #[test]
    fn candidate_recipe_infers_universal_methods_from_native_assets() {
        let repo = crate::github::RepoSummary {
            name: "demo".to_string(),
            html_url: "https://github.com/owner/demo".to_string(),
            description: None,
            homepage: None,
            logo: None,
            default_branch: "main".to_string(),
        };
        let asset = |name: &str| crate::github::ReleaseAsset {
            name: name.to_string(),
            size: 0,
        };
        let release = crate::github::ReleaseInfo {
            tag_name: "v1.2.3".to_string(),
            assets: vec![
                asset("demo-1.2.3-linux-x86_64.AppImage"),
                asset("demo-1.2.3-linux-x86_64.deb"),
                asset("demo-1.2.3-linux-x86_64.rpm"),
                asset("demo-1.2.3-linux-x86_64.flatpak"),
                asset("demo-1.2.3-linux-x86_64.snap"),
                asset("demo-1.2.3-macos-universal.dmg"),
            ],
        };

        let (recipe, _, analysis) = super::candidate_recipe("owner", &repo, Some(&release), None);
        assert_eq!(recipe.methods.len(), 5);
        if let Err(error) = recipe.validate() {
            panic!("recipe should validate: {error}");
        }
        let formats: Vec<&str> = recipe
            .methods
            .iter()
            .filter_map(|method| method.universal.as_ref())
            .map(|spec| spec.format.as_str())
            .collect();
        assert_eq!(formats, vec!["appimage", "deb", "flatpak", "rpm", "snap"]);
        let deb = recipe
            .methods
            .iter()
            .find(|method| method.id == "universal-linux-x86_64-deb")
            .unwrap();
        assert_eq!(deb.when.manager, vec!["apt-get"]);
        let flatpak = recipe
            .methods
            .iter()
            .find(|method| method.id == "universal-linux-x86_64-flatpak")
            .unwrap();
        assert_eq!(
            flatpak.universal.as_ref().and_then(|spec| spec.scope),
            Some(UniversalScope::User)
        );
        let snap = recipe
            .methods
            .iter()
            .find(|method| method.id == "universal-linux-x86_64-snap")
            .unwrap();
        assert_eq!(
            snap.universal.as_ref().and_then(|spec| spec.scope),
            Some(UniversalScope::System)
        );
        assert!(analysis.installer_only);
    }

    #[test]
    fn icon_resolves_from_recipe_icon_or_source_owner() {
        let mut value = base_recipe();
        let recipe = parse(value.clone());
        assert_eq!(
            recipe.icon_url(None).as_deref(),
            Some("https://github.com/owner.png?size=200")
        );
        assert_eq!(
            recipe
                .icon_url(Some(
                    "https://raw.githubusercontent.com/acme/demo/HEAD/easyai.json"
                ))
                .as_deref(),
            Some("https://github.com/acme.png?size=200")
        );

        value["icon"] = json!("https://example.com/icon.png");
        assert_eq!(
            parse(value.clone()).icon_url(None).as_deref(),
            Some("https://example.com/icon.png")
        );

        value["icon"] = json!("http://example.com/icon.png");
        let err = parse(value).validate().unwrap_err();
        assert!(err.contains("icon must be an https:// URL"), "{err}");
    }

    #[test]
    fn legacy_install_is_rejected_with_migration_hint() {
        let mut value = base_recipe();
        value.as_object_mut().unwrap().remove("methods");
        value["install"] = json!({ "kind": "github-release-binary" });
        let err = parse(value).validate().unwrap_err();
        assert!(err.contains("old 'install'"), "{err}");
        assert!(err.contains("demo"), "{err}");
    }

    #[test]
    fn missing_methods_is_rejected() {
        let mut value = base_recipe();
        value["methods"] = json!([]);
        let err = parse(value).validate().unwrap_err();
        assert!(err.contains("no installation methods"), "{err}");
    }

    #[test]
    fn duplicate_method_ids_are_rejected() {
        let mut value = base_recipe();
        let method = value["methods"][0].clone();
        value["methods"].as_array_mut().unwrap().push(method);
        let err = parse(value).validate().unwrap_err();
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn unsupported_method_kind_is_rejected_by_serde() {
        let mut value = base_recipe();
        value["methods"][0]["kind"] = json!("pip");
        assert!(serde_json::from_value::<Recipe>(value).is_err());
    }

    #[test]
    fn method_without_version_is_rejected() {
        let mut value = base_recipe();
        value["methods"][0]
            .as_object_mut()
            .unwrap()
            .remove("version");
        let err = parse(value).validate().unwrap_err();
        assert!(err.contains("version source"), "{err}");
    }

    #[test]
    fn method_without_uninstall_is_rejected() {
        let mut value = base_recipe();
        value["methods"][0]
            .as_object_mut()
            .unwrap()
            .remove("uninstall");
        let err = parse(value).validate().unwrap_err();
        assert!(err.contains("uninstall"), "{err}");
    }

    #[test]
    fn script_requires_an_explicit_uninstall_boundary() {
        let mut value = base_recipe();
        value["methods"] = json!([{
            "id": "script",
            "kind": "script",
            "version": { "type": "command", "command": ["demo"] },
            "script": { "url": "https://example.com/install.sh" },
            "uninstall": { "keep_paths": [] }
        }]);
        let err = parse(value.clone()).validate().unwrap_err();
        assert!(err.contains("uninstall.command"), "{err}");
        value["methods"][0]["uninstall"] = json!({ "command": ["demo", "uninstall"] });
        parse(value).validate().unwrap();
    }

    #[test]
    fn container_requires_image_and_tag_or_digest() {
        let mut value = base_recipe();
        value["methods"] = json!([{
            "id": "container",
            "kind": "container",
            "version": { "type": "image", "image": "demo" },
            "image": { "image": "demo/demo" },
            "uninstall": { "native": true }
        }]);
        let err = parse(value).validate().unwrap_err();
        assert!(err.contains("tag or digest"), "{err}");
    }

    #[test]
    fn container_build_and_compose_require_pinned_sources() {
        let mut value = base_recipe();
        value["methods"] = json!([{
            "id": "compose",
            "kind": "container",
            "version": { "type": "git" },
            "compose": { "file": "compose.yaml", "services": ["web"] },
            "uninstall": { "native": true }
        }]);
        let err = parse(value.clone()).validate().unwrap_err();
        assert!(err.contains("source"), "{err}");
        value["methods"][0]["source"] = json!({
            "git": "https://github.com/owner/repo.git",
            "ref": "abc123"
        });
        parse(value.clone()).validate().unwrap();

        value["methods"] = json!([{
            "id": "build",
            "kind": "container",
            "version": { "type": "git" },
            "image": { "image": "easyai-repo", "tag": "local" },
            "container_build": { "context": ".", "dockerfile": "Dockerfile" },
            "source": {
                "git": "https://github.com/owner/repo.git",
                "ref": "abc123"
            },
            "uninstall": { "native": true }
        }]);
        parse(value.clone()).validate().unwrap();
        value["methods"][0]["compose"] = json!({ "file": "compose.yaml" });
        let err = parse(value).validate().unwrap_err();
        assert!(err.contains("cannot combine compose"), "{err}");
    }

    #[test]
    fn source_requires_pinned_ref_and_build_commands() {
        let mut value = base_recipe();
        value["methods"] = json!([{
            "id": "source",
            "kind": "source",
            "advanced": true,
            "source": {
                "git": "https://github.com/owner/repo",
                "build": { "commands": [] }
            },
            "version": { "type": "git" },
            "uninstall": { "remove_paths": ["{app_dir}"] }
        }]);
        let err = parse(value).validate().unwrap_err();
        assert!(err.contains("pinned ref"), "{err}");
    }

    #[test]
    fn every_kind_rejects_missing_required_fields() {
        let cases = [
            (
                json!({
                    "id": "package",
                    "kind": "package-manager",
                    "version": { "type": "registry", "package": "demo" },
                    "uninstall": { "native": true }
                }),
                "package section",
            ),
            (
                json!({
                    "id": "language",
                    "kind": "language",
                    "version": { "type": "registry", "package": "demo" },
                    "uninstall": { "keep_paths": [] }
                }),
                "language section",
            ),
            (
                json!({
                    "id": "script",
                    "kind": "script",
                    "version": { "type": "command", "command": ["demo"] },
                    "uninstall": { "command": ["demo"] }
                }),
                "script section",
            ),
            (
                json!({
                    "id": "universal",
                    "kind": "universal",
                    "version": { "type": "command", "command": ["demo"] },
                    "uninstall": { "native": true }
                }),
                "universal section",
            ),
            (
                json!({
                    "id": "vcs",
                    "kind": "vcs",
                    "source": { "git": "https://example.com/demo", "ref": "v1.0.0" },
                    "version": { "type": "git" },
                    "uninstall": { "keep_paths": [] }
                }),
                "language or package",
            ),
            (
                json!({
                    "id": "portable",
                    "kind": "portable",
                    "version": { "type": "github-release", "repo": "owner/repo" },
                    "uninstall": { "keep_paths": [] }
                }),
                "source section",
            ),
        ];

        for (method, expected) in cases {
            let mut value = base_recipe();
            value["methods"] = json!([method]);
            let err = parse(value).validate().unwrap_err();
            assert!(err.contains(expected), "expected {expected}, got {err}");
        }
    }

    #[test]
    fn imported_old_schema_is_not_loaded() {
        let directory = temp_catalog_dir("old-import");
        let imported_dir = directory.join("catalog/imported");
        std::fs::create_dir_all(&imported_dir).unwrap();
        let old = json!({
            "recipe": {
                "id": "legacy",
                "name": "Legacy",
                "platforms": ["linux-x86_64"],
                "install": {
                    "kind": "github-release-binary",
                    "repo": "owner/repo",
                    "asset": { "linux-x86_64": "demo.tgz" }
                },
                "service": {
                    "command": ["demo"],
                    "health_url": "http://127.0.0.1:9999"
                },
                "uninstall": { "keep_paths": [] }
            },
            "source": {
                "url": "https://example.com/easyai.json",
                "sha256": "abc",
                "importedAt": "0"
            }
        });
        std::fs::write(
            imported_dir.join("legacy.json"),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        assert!(find(&directory, "legacy").is_err());
        assert_eq!(
            entries(&directory).unwrap().len(),
            super::bundled().unwrap().len()
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn usage_items_include_the_launch_command() {
        let usage: super::Usage = serde_json::from_value(json!({
            "launch": {
                "command": "{install_dir}/bin/demo",
                "source": "artifact",
                "confidence": "high"
            },
            "inferred": true,
            "source": "artifact",
            "confidence": "high"
        }))
        .unwrap();
        assert!(usage.inferred);
        assert_eq!(usage.source.as_deref(), Some("artifact"));
        assert_eq!(usage.confidence.as_deref(), Some("high"));
        let items = usage.items();
        assert!(items
            .iter()
            .any(|item| item.id == "launch" && item.kind == "launch"));
        usage.validate("demo").unwrap();
    }

    #[test]
    fn candidate_recipe_uses_inferred_category_and_launch() {
        let repo = crate::github::RepoSummary {
            name: "BeefTV".to_string(),
            html_url: "https://github.com/glanderness/BeefTV".to_string(),
            description: Some("AI Native Video workspace".to_string()),
            homepage: Some("https://beeftv.app/".to_string()),
            logo: None,
            default_branch: "main".to_string(),
        };
        let release = crate::github::ReleaseInfo {
            tag_name: "v2.1.6".to_string(),
            assets: vec![crate::github::ReleaseAsset {
                name: "BeefTV-v2.1.6-linux-amd64.zip".to_string(),
                size: 10,
            }],
        };
        let inference = crate::usage_infer::Inference {
            category: Some(super::Category::DesktopApp),
            launch: Some(super::LaunchUsage {
                command: "{install_dir}/BeefTV-linux/BeefTV".to_string(),
                source: Some("artifact".to_string()),
                confidence: Some("high".to_string()),
            }),
            cli: vec![super::CliUsage {
                id: Some("cli-help".to_string()),
                label: "CLI help".to_string(),
                command: "{install_dir}/BeefTV-linux/cli/beeftv --help".to_string(),
                description: None,
            }],
            warnings: Vec::new(),
            source: "artifact".to_string(),
            confidence: "high".to_string(),
        };
        let (recipe, _, _) =
            super::candidate_recipe("glanderness", &repo, Some(&release), Some(&inference));
        assert_eq!(recipe.category, Some(super::Category::DesktopApp));
        let usage = recipe.usage.as_ref().unwrap();
        assert!(usage.inferred);
        assert_eq!(
            usage.launch.as_ref().unwrap().command,
            "{install_dir}/BeefTV-linux/BeefTV"
        );
        assert_eq!(usage.cli.len(), 1);
        assert_eq!(usage.cli[0].label, "CLI help");
        assert!(recipe.methods.iter().all(|method| !method.is_manageable()));
    }

    #[test]
    fn candidate_recipe_drops_a_category_its_usage_cannot_satisfy() {
        let repo = crate::github::RepoSummary {
            name: "multica".to_string(),
            html_url: "https://github.com/multica-ai/multica".to_string(),
            description: Some("Make humans and AI agents work as one team.".to_string()),
            homepage: Some("https://multica.ai".to_string()),
            logo: None,
            default_branch: "main".to_string(),
        };
        let release = crate::github::ReleaseInfo {
            tag_name: "v0.11.1".to_string(),
            assets: vec![crate::github::ReleaseAsset {
                name: "multica-cli-0.11.1-linux-amd64.tar.gz".to_string(),
                size: 10,
            }],
        };
        // The launch executable was found, so the inferrer calls this a CLI
        // tool, but it found no `cli/` entry to advertise as CLI usage.
        let inference = crate::usage_infer::Inference {
            category: Some(super::Category::CliTool),
            launch: Some(super::LaunchUsage {
                command: "{install_dir}/multica".to_string(),
                source: Some("artifact".to_string()),
                confidence: Some("high".to_string()),
            }),
            cli: Vec::new(),
            warnings: Vec::new(),
            source: "artifact".to_string(),
            confidence: "high".to_string(),
        };
        let (recipe, _, _) =
            super::candidate_recipe("multica-ai", &repo, Some(&release), Some(&inference));
        assert_eq!(recipe.category, None);
        recipe.validate().unwrap();
    }

    #[test]
    fn update_imported_recipe_preserves_source() {
        let directory = temp_catalog_dir("update-import");
        let mut recipe = parse(base_recipe());
        recipe.usage = Some(super::Usage {
            website: Some("https://example.com".to_string()),
            ..Default::default()
        });
        let source = RecipeSource {
            url: "https://github.com/owner/repo".to_string(),
            sha256: "abc".to_string(),
            imported_at: "0".to_string(),
        };
        store_imported(&directory, &recipe, &source).unwrap();
        recipe.category = Some(super::Category::DesktopApp);
        recipe.usage.as_mut().unwrap().launch = Some(super::LaunchUsage {
            command: "{install_dir}/demo".to_string(),
            source: Some("artifact".to_string()),
            confidence: Some("high".to_string()),
        });
        let updated = super::update_imported_recipe(&directory, &recipe).unwrap();
        assert_eq!(
            updated.source.as_ref().unwrap().url,
            "https://github.com/owner/repo"
        );
        let stored = find(&directory, "demo").unwrap();
        assert_eq!(stored.recipe.category, Some(super::Category::DesktopApp));
        assert!(stored
            .recipe
            .usage
            .as_ref()
            .and_then(|usage| usage.launch.as_ref())
            .is_some());
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn imported_entries_follow_creation_order() {
        let directory = temp_catalog_dir("creation-order");
        let source = |imported_at: &str| RecipeSource {
            url: "https://example.com/easyai.json".to_string(),
            sha256: "abc".to_string(),
            imported_at: imported_at.to_string(),
        };
        // Ids are deliberately in reverse alphabetical order so that an
        // id-based sort would produce the opposite sequence.
        let mut newer = parse(base_recipe());
        newer.id = "aaa-newer".to_string();
        newer.name = "Newer".to_string();
        let mut older = parse(base_recipe());
        older.id = "zzz-older".to_string();
        older.name = "Older".to_string();
        store_imported(&directory, &newer, &source("200")).unwrap();
        store_imported(&directory, &older, &source("100")).unwrap();

        let ids: Vec<String> = entries(&directory)
            .unwrap()
            .into_iter()
            .map(|entry| entry.recipe.id)
            .collect();
        let bundled = super::bundled().unwrap().len();
        assert_eq!(ids.len(), bundled + 2);
        assert_eq!(&ids[bundled..], &["zzz-older", "aaa-newer"]);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn merges_method_usage_with_recipe_defaults() {
        let mut value = base_recipe();
        value["usage"] = json!({
            "ui_url": "http://127.0.0.1:8080",
            "api": { "base_url": "http://127.0.0.1:8080/api" },
            "cli": [
                { "id": "cli-run", "label": "Run", "command": "demo run" }
            ]
        });
        value["methods"][0]["usage"] = json!({
            "ui_url": "http://127.0.0.1:3000",
            "cli": []
        });
        let recipe = parse(value);
        let method = recipe.method("release").unwrap();
        let usage = recipe.effective_usage(method).unwrap();
        assert_eq!(usage.ui_url.as_deref(), Some("http://127.0.0.1:3000"));
        assert_eq!(
            usage.api.as_ref().unwrap().base_url.as_deref(),
            Some("http://127.0.0.1:8080/api")
        );
        assert!(usage.cli.is_empty());
    }

    #[test]
    fn usage_items_have_stable_ids_and_reject_duplicates() {
        let usage: super::Usage = serde_json::from_value(json!({
            "cli": [
                { "label": "Pull a model", "command": "demo pull" },
                { "id": "custom", "label": "Run", "command": "demo run" }
            ]
        }))
        .unwrap();
        let items = usage.items();
        assert_eq!(items[0].id, "cli-pull-a-model");
        assert_eq!(items[1].id, "custom");
        usage.validate("demo").unwrap();

        let duplicate: super::Usage = serde_json::from_value(json!({
            "cli": [
                { "id": "same", "label": "One", "command": "demo one" },
                { "id": "same", "label": "Two", "command": "demo two" }
            ]
        }))
        .unwrap();
        let err = duplicate.validate("demo").unwrap_err();
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn category_requirements_are_enforced() {
        let cases = [
            (
                "llm-runtime",
                json!({ "api": { "base_url": "http://127.0.0.1:11434" } }),
                true,
            ),
            ("llm-runtime", json!({}), false),
            ("web-ui", json!({ "ui_url": "http://127.0.0.1:3000" }), true),
            ("web-ui", json!({}), false),
            (
                "image-generation",
                json!({ "ui_url": "http://127.0.0.1:8188", "notes": "Models go in models/." }),
                true,
            ),
            (
                "image-generation",
                json!({ "ui_url": "http://127.0.0.1:8188" }),
                false,
            ),
            (
                "cli-tool",
                json!({ "cli": [{ "id": "cli-run", "label": "Run", "command": "demo run" }] }),
                true,
            ),
            ("cli-tool", json!({}), false),
            (
                "desktop-app",
                json!({ "website": "https://example.com" }),
                true,
            ),
            ("desktop-app", json!({}), false),
        ];
        for (category, usage, valid) in cases {
            let mut value = base_recipe();
            value["category"] = json!(category);
            value["usage"] = usage;
            let result = parse(value).validate();
            assert_eq!(result.is_ok(), valid, "category {category}: {result:?}");
        }
    }

    #[test]
    fn usage_urls_are_validated_and_deduplicated() {
        let mut value = base_recipe();
        value["usage"] = json!({
            "ui_url": "http://127.0.0.1:3000",
            "api": {
                "base_url": "http://127.0.0.1:11434",
                "openai_base_url": "http://127.0.0.1:11434/v1",
                "docs_url": "https://docs.example.com"
            },
            "docs_url": "https://docs.example.com",
            "cli": [
                { "label": "Run", "command": "demo run" }
            ],
            "notes": "Open the web UI."
        });
        let recipe = parse(value.clone());
        recipe.validate().unwrap();
        let urls = recipe.usage.as_ref().unwrap().declared_urls();
        assert_eq!(urls.len(), 4);
        assert!(urls.contains(&"http://127.0.0.1:3000".to_string()));
        assert!(urls.contains(&"https://docs.example.com".to_string()));
        assert!(recipe
            .usage
            .as_ref()
            .unwrap()
            .declares("http://127.0.0.1:11434"));
        assert!(!recipe
            .usage
            .as_ref()
            .unwrap()
            .declares("https://example.com/other"));

        value["usage"]["ui_url"] = json!("ftp://example.com");
        let err = parse(value).validate().unwrap_err();
        assert!(err.contains("invalid URL"), "{err}");
    }

    #[test]
    fn imported_recipe_rejects_elevation() {
        let mut value = base_recipe();
        value["methods"][0]["service"]["command"] = json!(["sudo", "demo"]);
        let recipe = parse(value);
        let err = recipe.validate_for_import("linux-x86_64").unwrap_err();
        assert!(err.contains("elevation"), "{err}");
    }

    #[test]
    fn imported_recipe_rejects_unsupported_platform() {
        let recipe = parse(base_recipe());
        let err = recipe.validate_for_import("macos-aarch64").unwrap_err();
        assert!(err.contains("does not support"), "{err}");
    }

    #[test]
    fn sha256_matches_known_value() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn identifies_github_repository_urls() {
        let url = reqwest::Url::parse("https://github.com/owner/repo").unwrap();
        assert_eq!(
            github_repo_parts(&url),
            Some(("owner".to_string(), "repo".to_string()))
        );
        let url = reqwest::Url::parse("https://github.com/owner/repo.git").unwrap();
        assert_eq!(
            github_repo_parts(&url),
            Some(("owner".to_string(), "repo".to_string()))
        );
        let url = reqwest::Url::parse("https://github.com/owner/repo/tree/main").unwrap();
        assert_eq!(github_repo_parts(&url), None);
    }

    fn temp_catalog_dir(label: &str) -> std::path::PathBuf {
        let directory =
            std::env::temp_dir().join(format!("easyai-catalog-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn candidate_recipe_merges_readme_methods_with_release_methods() {
        let repo = crate::github::RepoSummary {
            name: "demo".to_string(),
            html_url: "https://github.com/acme/demo".to_string(),
            description: None,
            homepage: None,
            logo: None,
            default_branch: "main".to_string(),
        };
        let release = crate::github::ReleaseInfo {
            tag_name: "v1.0.0".to_string(),
            assets: vec![crate::github::ReleaseAsset {
                name: "demo-1.0.0-linux-x86_64.tar.gz".to_string(),
                size: 0,
            }],
        };
        let readme = "## Installation\n\n```bash\nnpx demo@1.0.0\ndocker compose up -d\n```\n";
        let paths = vec!["compose.yaml".to_string()];
        let (recipe, warnings, _) = super::candidate_recipe_with_readme(
            "acme",
            &repo,
            Some(&release),
            None,
            Some(readme),
            &paths,
            Some("abc123"),
        );
        assert!(!recipe.draft);
        assert!(recipe
            .methods
            .iter()
            .any(|method| method.kind == MethodKind::Release));
        assert!(recipe.methods.iter().any(|method| {
            method
                .language
                .as_ref()
                .is_some_and(|language| language.package == "demo")
        }));
        assert!(recipe.methods.iter().any(|method| method.compose.is_some()));
        assert!(warnings.iter().any(|warning| warning.contains("README")));
        if let Err(error) = recipe.validate() {
            panic!("README-derived recipe should validate: {error}");
        }
    }

    #[test]
    fn imported_recipe_roundtrip() {
        let directory = temp_catalog_dir("roundtrip");
        let recipe = parse(base_recipe());
        let source = RecipeSource {
            url: "https://example.com/easyai.json".to_string(),
            sha256: "abc".to_string(),
            imported_at: "0".to_string(),
        };
        store_imported(&directory, &recipe, &source).unwrap();
        assert_eq!(
            entries(&directory).unwrap().len(),
            super::bundled().unwrap().len() + 1
        );
        let imported = find(&directory, "demo").unwrap();
        assert_eq!(
            imported.source.as_ref().unwrap().url,
            "https://example.com/easyai.json"
        );
        remove_recipe(&directory, "demo").unwrap();
        assert!(find(&directory, "demo").is_err());
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn t3code_release_assets_yield_linux_methods_on_their_own() {
        let repo = crate::github::RepoSummary {
            name: "t3code".to_string(),
            html_url: "https://github.com/pingdotgg/t3code".to_string(),
            description: None,
            homepage: Some("https://t3.codes".to_string()),
            logo: None,
            default_branch: "main".to_string(),
        };
        let asset = |name: &str, size: u64| crate::github::ReleaseAsset {
            name: name.to_string(),
            size,
        };
        let release = crate::github::ReleaseInfo {
            tag_name: "v0.1.18".to_string(),
            assets: vec![
                asset("builder-debug.yml", 2887),
                asset("t3-0.1.18-darwin-arm64.tar.gz", 163_611_226),
                asset("t3-0.1.18-linux-x64.tar.gz", 197_752_910),
                asset("t3-0.1.18-win32-x64.zip", 197_721_282),
                asset("T3-Code-0.1.18-amd64.deb", 225_077_396),
                asset("T3-Code-0.1.18-x64.exe", 435_886_144),
                asset("T3-Code-x86_64.AppImage", 267_989_345),
            ],
        };
        let (recipe, warnings, analysis) =
            super::candidate_recipe("pingdotgg", &repo, Some(&release), None);
        assert!(!recipe.methods.is_empty(), "warnings: {warnings:?}");
        assert!(!analysis.assets_present || !recipe.methods.is_empty());
        let kinds: Vec<&str> = recipe
            .methods
            .iter()
            .filter(|method| method.when.os.contains(&"linux".to_string()))
            .map(|method| method.kind.as_str())
            .collect();
        assert!(kinds.contains(&"release"));
        assert!(kinds.contains(&"universal"));
        let availability =
            super::Availability::describe(&recipe, "linux-x86_64", &analysis).unwrap();
        assert!(availability.supported);
        assert!(availability.hint.is_none());
    }

    #[test]
    fn oversized_release_archives_are_not_inspected() {
        let asset = |name: &str, size: u64| crate::github::ReleaseAsset {
            name: name.to_string(),
            size,
        };
        let huge = crate::github::ReleaseInfo {
            tag_name: "v0.1.18".to_string(),
            assets: vec![asset("t3-0.1.18-linux-x64.tar.gz", 197_752_910)],
        };
        assert!(super::inference_archive_inspectable(&huge, "linux-x86_64"));
        let too_big = crate::github::ReleaseInfo {
            tag_name: "v1.0.0".to_string(),
            assets: vec![asset("app-1.0.0-linux-x64.tar.gz", 250_000_000)],
        };
        assert!(!super::inference_archive_inspectable(
            &too_big,
            "linux-x86_64"
        ));
        let web_only = crate::github::ReleaseInfo {
            tag_name: "v0.1.18".to_string(),
            assets: vec![asset("t3-0.1.18-linux-x64.tar.gz", 0)],
        };
        assert!(!super::inference_archive_inspectable(
            &web_only,
            "linux-x86_64"
        ));
    }
}
