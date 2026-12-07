use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::net::TcpStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::catalog::{
    DetachMode, HealthCheck, Method, MethodKind, Recipe, StopSpec, UniversalScope,
};
use crate::db::InstalledApp;
use crate::jobs::JobLogger;
use crate::logging;
use crate::probe;

/// A service log is rotated once it exceeds this size.
const SERVICE_LOG_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// The filename an AppImage is installed under inside the app directory.
const APPIMAGE_FILE: &str = "app.AppImage";

/// Without an active health check, require the child to stay alive for this
/// long after the initial grace period. This closes the race where a process
/// exits just after EasyAI's first liveness check.
const NO_HEALTH_SETTLE: Duration = Duration::from_millis(750);

pub struct MethodContext<'a> {
    pub recipe: &'a Recipe,
    pub method: &'a Method,
    pub app_data: &'a Path,
    /// Overrides where apps are installed; `None` keeps `<app_data>/apps`.
    pub install_root: Option<&'a Path>,
    pub platform: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Bom {
    pub app_id: String,
    pub method_id: String,
    pub paths: Vec<String>,
    pub services: Vec<String>,
    pub env: Vec<String>,
    pub commands: Vec<Vec<String>>,
}

pub fn install(ctx: &MethodContext<'_>, log: &mut JobLogger) -> Result<InstalledApp, String> {
    let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
    let app = match ctx.method.kind {
        MethodKind::Release => install_release(ctx, log)?,
        MethodKind::Portable => install_portable(ctx, &app_dir, log)?,
        MethodKind::Container => install_container(ctx, log)?,
        MethodKind::PackageManager => install_package(ctx, log)?,
        MethodKind::Language => install_language(ctx, &app_dir, log)?,
        MethodKind::Script => install_script(ctx, &app_dir, log)?,
        MethodKind::Source => install_source(ctx, &app_dir, log)?,
        MethodKind::Vcs => install_vcs(ctx, &app_dir, log)?,
        MethodKind::Universal => install_universal(ctx, &app_dir, log)?,
    };
    let mut app = app;
    let bom = Bom {
        app_id: ctx.recipe.id.clone(),
        method_id: ctx.method.id.clone(),
        paths: vec![app.install_dir.clone()],
        services: Vec::new(),
        env: ctx
            .method
            .service
            .as_ref()
            .map(|service| {
                service
                    .env
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect()
            })
            .unwrap_or_default(),
        commands: ctx
            .method
            .all_commands()
            .into_iter()
            .cloned()
            .collect(),
    };
    let bom_path = write_bom(ctx.app_data, &bom)?;
    app.bom_path = Some(bom_path);
    Ok(app)
}

pub fn start(
    ctx: &MethodContext<'_>,
    record: &InstalledApp,
    log: &mut JobLogger,
    launch_command: Option<&[String]>,
) -> Result<(), String> {
    if ctx.method.kind == MethodKind::Container {
        let runtime = container_runtime(ctx.method)?;
        run_command(
            &[runtime.clone(), "start".to_string(), container_name(&ctx.recipe.id)],
            None,
            &HashMap::new(),
            log,
        )?;
        return wait_for_health(ctx, None, log, Duration::from_secs(30));
    }
    let command = resolve_start_command(ctx, record, launch_command)?;
    let logs = probe::logs_dir(ctx.app_data);
    fs::create_dir_all(&logs)
        .map_err(|err| format!("Failed to create log directory: {err}"))?;
    let service_log = logs.join(format!("{}-service.log", ctx.recipe.id));
    logging::rotate_if_large(&service_log, SERVICE_LOG_MAX_BYTES);
    let stdout = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&service_log)
        .map_err(|err| format!("Failed to open service log: {err}"))?;
    let stderr = stdout
        .try_clone()
        .map_err(|err| format!("Failed to open service log: {err}"))?;

    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .envs(service_env(ctx.method))
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Failed to start {}: {err}", ctx.recipe.name))?;
    let pid = child.id() as i32;
    if let Err(err) = wait_until_ready(ctx, record, log, &mut child, &service_log) {
        // A failed start must not leave a stray process group behind. Only
        // signal a live child, so a reused PID can never be targeted.
        if child.try_wait().ok().flatten().is_none() {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = child.wait();
        clear_pid_if_matches(ctx.app_data, &ctx.recipe.id, pid);
        return Err(err);
    }
    if child
        .try_wait()
        .map_err(|err| format!("Failed to check {}: {err}", ctx.recipe.name))?
        .is_none()
    {
        write_pid(ctx.app_data, &ctx.recipe.id, pid)?;
        log.log(format!("Started process {pid}."));
        let app_data = ctx.app_data.to_path_buf();
        let app_id = ctx.recipe.id.clone();
        std::thread::spawn(move || {
            let _ = child.wait();
            clear_pid_if_matches(&app_data, &app_id, pid);
        });
    } else {
        let _ = fs::remove_file(probe::pid_path(ctx.app_data, &ctx.recipe.id));
        log.log("Started as a self-daemonizing process; status is tracked by its health check.");
    }
    Ok(())
}

/// Start commands come from an explicit contract only. Guessing a bare
/// executable is what made one-shot CLIs look like running services.
fn resolve_start_command(
    ctx: &MethodContext<'_>,
    record: &InstalledApp,
    launch_command: Option<&[String]>,
) -> Result<Vec<String>, String> {
    let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
    if let Some(command) = launch_command.filter(|command| !command.is_empty()) {
        return Ok(expand_command(command, record, &app_dir));
    }
    if let Some(command) = ctx.method.start_command() {
        return Ok(expand_command(command, record, &app_dir));
    }
    if ctx.method.is_appimage() {
        return Ok(vec![app_dir
            .join(APPIMAGE_FILE)
            .to_string_lossy()
            .to_string()]);
    }
    Err(format!(
        "{} has no verified start command, so Start is unavailable. Configure a long-running command in the Start command field (for example \"{{install_dir}}/app serve\") and test it first. An executable in the install directory is not a service by itself.",
        ctx.recipe.name
    ))
}

/// Waits for a start to become ready, and turns an early exit into an
/// actionable diagnosis instead of a generic "exited immediately".
fn wait_until_ready(
    ctx: &MethodContext<'_>,
    record: &InstalledApp,
    log: &mut JobLogger,
    child: &mut Child,
    service_log: &Path,
) -> Result<(), String> {
    let health = ctx.method.effective_health();
    let detach = ctx.method.detach_mode();
    let timeout = Duration::from_millis(ctx.method.ready_timeout_ms());
    // Process-only checks just need a short grace; an active check may need
    // the full readiness timeout to come up.
    let grace = timeout.min(Duration::from_millis(500));
    let active = health.is_active();
    let settle = if active { Duration::ZERO } else { NO_HEALTH_SETTLE };
    let started = Instant::now();
    let mut exited: Option<ExitStatus> = None;
    let mut stable_since: Option<Instant> = None;

    loop {
        if exited.is_none() {
            exited = child
                .try_wait()
                .map_err(|err| format!("Failed to check whether {} started: {err}", ctx.recipe.name))?;
        }
        let alive = exited.is_none();
        let healthy = match &health {
            HealthCheck::Process | HealthCheck::None => alive,
            other => check_health(other, ctx, record),
        };

        if let Some(status) = exited {
            if detach != DetachMode::Daemonize {
                return Err(diagnose_early_exit(ctx, status, service_log));
            }
            if !active {
                return Err(format!(
                    "{} daemonized but declares no active health check, so its status cannot be tracked.",
                    ctx.recipe.name
                ));
            }
        }
        if healthy && started.elapsed() >= grace {
            let since = *stable_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= settle {
                if active {
                    log.log(format!("Health check passed ({}).", health.label()));
                } else {
                    log.log("Started without health monitoring.");
                }
                return Ok(());
            }
        } else {
            stable_since = None;
        }
        if started.elapsed() >= timeout {
            log.log("Health check timed out.");
            return Err(format!(
                "{} did not become healthy within {} ms using its {} health check.",
                ctx.recipe.name,
                timeout.as_millis(),
                health.label()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EarlyExitKind {
    OneShotCli,
    AuthRequired,
    PrerequisiteMissing,
    Crashed,
    Unknown,
}

pub(crate) fn classify_early_exit(status: ExitStatus, text: &str) -> EarlyExitKind {
    let lower = text.to_ascii_lowercase();
    let looks_like_help = lower.lines().any(|line| {
        let line = line.trim();
        line == "usage" || line.starts_with("usage ") || line.starts_with("usage:")
    }) || (lower.contains("--help") && lower.contains("command"));
    let needs_auth = [
        "not logged in",
        "unauthorized",
        "authentication required",
        "please log in",
        "run `login`",
        "no credentials",
        "not authenticated",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    // A daemon can reject an otherwise-correct start command because a runtime
    // it depends on is not installed yet (for example Multica requires at
    // least one supported AI agent CLI). That is not a wrong command.
    let missing_prerequisite = [
        "at least one supported",
        "no ai agent clis were detected",
        "no supported cli",
        "install at least one supported cli",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    if needs_auth {
        EarlyExitKind::AuthRequired
    } else if missing_prerequisite {
        EarlyExitKind::PrerequisiteMissing
    } else if status.success() && looks_like_help {
        EarlyExitKind::OneShotCli
    } else if !status.success() {
        EarlyExitKind::Crashed
    } else {
        EarlyExitKind::Unknown
    }
}

/// A few leading lines say much more than the last line of a help screen.
pub(crate) fn log_excerpt(path: &Path) -> String {
    let Ok(content) = fs::read_to_string(path) else {
        return String::new();
    };
    let excerpt: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(3)
        .collect();
    let joined = excerpt.join(" | ");
    joined.chars().take(300).collect()
}

fn diagnose_early_exit(
    ctx: &MethodContext<'_>,
    status: ExitStatus,
    service_log: &Path,
) -> String {
    let text = fs::read_to_string(service_log).unwrap_or_default();
    let excerpt = log_excerpt(service_log);
    let detail = if excerpt.is_empty() {
        String::new()
    } else {
        format!(" Output: {excerpt}.")
    };
    let advice = match classify_early_exit(status, &text) {
        EarlyExitKind::OneShotCli => " It printed its command-line help, so it is a one-shot CLI rather than a long-running service. Configure a start command that stays in the foreground (often a `serve`/`daemon start --foreground` subcommand) and test it.",
        EarlyExitKind::AuthRequired => " It appears to need authentication or first-time setup. Run its login/setup command before starting it here.",
        EarlyExitKind::PrerequisiteMissing => " The start command looks correct, but the daemon exited because a required runtime or CLI is missing. Install at least one supported AI agent CLI (for example `claude` or `codex`) and try again.",
        EarlyExitKind::Crashed => " Check the service log for the failure and adjust the start command or its environment.",
        EarlyExitKind::Unknown => " It may be a command-line tool that does not stay running in the background; configure a long-running start command.",
    };
    format!(
        "{} exited immediately ({status}).{detail}{advice} See {}.",
        ctx.recipe.name,
        service_log.display()
    )
}

/// Waits up to `grace` for the child to exit. Returns its status when it died
/// during the grace period, or `None` when it is still running afterwards.
pub(crate) fn exited_during_grace(
    child: &mut Child,
    grace: Duration,
) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + grace;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Executables in an install directory, best name match first. These are
/// *candidates* for start-command detection, never commands to run directly.
pub(crate) fn launch_executables(install_dir: &Path, app_name: &str) -> Vec<PathBuf> {
    let wanted = app_name.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(u32, PathBuf)> = Vec::new();
    walk_executables(install_dir, 0, &mut |path| {
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let named = if stem == wanted {
            0
        } else if !stem.is_empty() && (stem.contains(&wanted) || wanted.contains(&stem)) {
            1
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("appimage"))
        {
            2
        } else {
            return;
        };
        scored.push((named * 1000 + path.components().count() as u32, path.to_path_buf()));
    });
    scored.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    scored.into_iter().map(|(_, path)| path).collect()
}

fn walk_executables(dir: &Path, depth: usize, visit: &mut impl FnMut(&Path)) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with('.') || name == "node_modules" || name == "__pycache__" {
                continue;
            }
            walk_executables(&path, depth + 1, visit);
        } else if file_type.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if entry
                    .metadata()
                    .map(|meta| meta.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
                {
                    visit(&path);
                }
            }
        }
    }
}

/// Only actively polled checks count as health monitoring; PID liveness is
/// already covered by `is_running`.
pub fn has_health(method: &Method) -> bool {
    method.is_manageable() && method.effective_health().is_active()
}

pub fn stop(
    ctx: &MethodContext<'_>,
    record: &InstalledApp,
    log: &mut JobLogger,
) -> Result<(), String> {
    if ctx.method.kind == MethodKind::Container {
        let runtime = container_runtime(ctx.method)?;
        run_command(
            &[runtime, "stop".to_string(), container_name(&ctx.recipe.id)],
            None,
            &HashMap::new(),
            log,
        )?;
        log.log("Container stopped.");
        return Ok(());
    }
    if let StopSpec::Command { command } = ctx.method.stop_spec() {
        let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
        let command = expand_command(command, record, &app_dir);
        run_command(&command, None, &service_env(ctx.method), log)?;
        log.log("Stop command completed.");
    } else if let Some(pid) = read_pid(ctx.app_data, &ctx.recipe.id) {
        if process_alive(pid) {
            log.log(format!("Stopping process {pid}."));
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline && process_alive(pid) {
                std::thread::sleep(Duration::from_millis(100));
            }
            if process_alive(pid) {
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
    }
    let _ = fs::remove_file(probe::pid_path(ctx.app_data, &ctx.recipe.id));
    log.log("Stopped.");
    Ok(())
}

pub fn uninstall(
    ctx: &MethodContext<'_>,
    record: &InstalledApp,
    log: &mut JobLogger,
) -> Result<(), String> {
    let uninstall = ctx
        .method
        .uninstall
        .as_ref()
        .ok_or_else(|| "Method has no uninstall behavior.".to_string())?;

    if let Some(command) = &uninstall.command {
        let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
        let command = expand_command(command, record, &app_dir);
        run_command(&command, None, &HashMap::new(), log)?;
    }

    match ctx.method.kind {
        MethodKind::Container => {
            let runtime = container_runtime(ctx.method)?;
            let name = container_name(&ctx.recipe.id);
            let _ = run_command(
                &[runtime, "rm".to_string(), "-f".to_string(), name],
                None,
                &HashMap::new(),
                log,
            );
        }
        MethodKind::PackageManager => {
            if let Some(package) = &ctx.method.package {
                let command = manager_uninstall(&package.manager, &package.package, ctx.method.elevation);
                run_command(&command, None, &HashMap::new(), log)?;
            }
        }
        MethodKind::Universal => {
            if let Some(universal) = &ctx.method.universal {
                if universal.format == "flatpak" {
                    let mut command = vec!["flatpak".to_string(), "uninstall".to_string()];
                    if universal.scope == Some(UniversalScope::User) {
                        command.push("--user".to_string());
                    }
                    command.push("-y".to_string());
                    command.push(universal.reference.clone());
                    run_command(&command, None, &HashMap::new(), log)?;
                } else if universal.format == "snap" {
                    run_command(
                        &[
                            "snap".to_string(),
                            "remove".to_string(),
                            universal.reference.clone(),
                        ],
                        None,
                        &HashMap::new(),
                        log,
                    )?;
                } else if universal.format == "nix" {
                    run_command(
                        &[
                            "nix".to_string(),
                            "profile".to_string(),
                            "remove".to_string(),
                            universal.reference.clone(),
                        ],
                        None,
                        &HashMap::new(),
                        log,
                    )?;
                }
            }
        }
        _ => {}
    }

    let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
    for path in uninstall
        .remove_paths
        .iter()
        .map(|path| expand_path(path, record, &app_dir))
    {
        if path.exists() {
            if path.is_dir() {
                fs::remove_dir_all(&path)
                    .map_err(|err| format!("Failed to remove {}: {err}", path.display()))?;
            } else {
                fs::remove_file(&path)
                    .map_err(|err| format!("Failed to remove {}: {err}", path.display()))?;
            }
        }
    }
    let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
    if !matches!(
        ctx.method.kind,
        MethodKind::PackageManager | MethodKind::Container | MethodKind::Universal
    ) && app_dir.exists()
    {
        fs::remove_dir_all(&app_dir)
            .map_err(|err| format!("Failed to remove {}: {err}", app_dir.display()))?;
    }
    let _ = fs::remove_file(probe::pid_path(ctx.app_data, &ctx.recipe.id));
    let _ = fs::remove_file(probe::bom_path(ctx.app_data, &ctx.recipe.id));
    log.log("Removed installed files.");
    Ok(())
}

/// Health check with the installation context needed to expand `{install_dir}`
/// in exec checks and to pass the declared environment.
pub fn health_for(method: &Method, record: &InstalledApp, app_data: &Path) -> bool {
    match method.effective_health() {
        HealthCheck::Http { url } => health_http(&url),
        HealthCheck::Port { port } => TcpStream::connect(("127.0.0.1", port)).is_ok(),
        HealthCheck::Exec { command } => {
            let app_dir = probe::app_dir(app_data, None, &record.app_id);
            let command = expand_command(&command, record, &app_dir);
            run_exec_health(&command, &service_env(method))
        }
        HealthCheck::ExecOutput { command, contains } => {
            let app_dir = probe::app_dir(app_data, None, &record.app_id);
            let command = expand_command(&command, record, &app_dir);
            run_exec_health_output(&command, &service_env(method), &contains)
        }
        HealthCheck::Process | HealthCheck::None => true,
    }
}

pub fn is_running(method: &Method, record: &InstalledApp, app_data: &Path) -> bool {
    if method.kind == MethodKind::Container {
        let Ok(runtime) = container_runtime(method) else {
            return false;
        };
        let output = Command::new(runtime)
            .args([
                "inspect",
                "-f",
                "{{.State.Running}}",
                &container_name(&record.app_id),
            ])
            .output();
        return output
            .map(|output| {
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).trim() == "true"
            })
            .unwrap_or(false);
    }
    if read_pid(app_data, &record.app_id)
        .map(process_alive)
        .unwrap_or(false)
    {
        return true;
    }
    // A self-daemonizing start leaves no live PID to track; its active health
    // check is the only reliable liveness signal.
    method.detach_mode() == DetachMode::Daemonize
        && has_health(method)
        && health_for(method, record, app_data)
}

fn install_release(
    ctx: &MethodContext<'_>,
    log: &mut JobLogger,
) -> Result<InstalledApp, String> {
    let source = ctx
        .method
        .source
        .as_ref()
        .ok_or_else(|| "Release method has no source.".to_string())?;
    let repo = source
        .repo
        .as_ref()
        .ok_or_else(|| "Release method has no repository.".to_string())?;
    let asset_template = probe::asset_for(source, ctx.platform)?;
    let release = fetch_latest_release(repo, &asset_template)?;
    let version = normalize_version(&release.tag)?;
    let asset_name = asset_template.replace("{version}", &version);
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == asset_name)
        .ok_or_else(|| format!("Release {version} does not include '{asset_name}'."))?;

    let downloads = probe::downloads_dir(ctx.app_data);
    fs::create_dir_all(&downloads)
        .map_err(|err| format!("Failed to create download directory: {err}"))?;
    let archive = downloads.join(format!("{version}-{asset_name}"));
    ensure_archive(&asset.url, &archive, source.sha256.as_deref(), log)?;

    let versions = probe::versions_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
    fs::create_dir_all(&versions)
        .map_err(|err| format!("Failed to create install directory: {err}"))?;
    let staging = versions.join(format!(".staging-{version}"));
    let install_dir = probe::version_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id, &version);
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    extract(&archive, &staging)?;
    if install_dir.exists() {
        fs::remove_dir_all(&install_dir)
            .map_err(|err| format!("Failed to replace existing install: {err}"))?;
    }
    fs::rename(&staging, &install_dir)
        .map_err(|err| format!("Failed to activate the new version: {err}"))?;
    let _ = fs::remove_file(&archive);

    let app = installed(ctx, version.clone(), install_dir.to_string_lossy().to_string());
    verify_binary(ctx, &app, log)?;
    log.log(format!("Installed {} {version}.", ctx.recipe.name));
    Ok(app)
}

fn install_portable(
    ctx: &MethodContext<'_>,
    app_dir: &Path,
    log: &mut JobLogger,
) -> Result<InstalledApp, String> {
    let source = ctx
        .method
        .source
        .as_ref()
        .ok_or_else(|| "Portable method has no source.".to_string())?;
    let url = if let Some(url) = &source.url {
        url.clone()
    } else {
        let repo = source
            .repo
            .as_ref()
            .ok_or_else(|| "Portable method has no repository.".to_string())?;
        let asset_template = probe::asset_for(source, ctx.platform)?;
        let release = fetch_latest_release(repo, &asset_template)?;
        let version = normalize_version(&release.tag)?;
        let asset_name = asset_template.replace("{version}", &version);
        release
            .assets
            .iter()
            .find(|asset| asset.name == asset_name)
            .ok_or_else(|| format!("Release does not include '{asset_name}'."))?
            .url
            .clone()
    };
    let downloads = probe::downloads_dir(ctx.app_data);
    fs::create_dir_all(&downloads)
        .map_err(|err| format!("Failed to create download directory: {err}"))?;
    let extension = url
        .rsplit('.')
        .next()
        .filter(|value| !value.is_empty())
        .unwrap_or("zip");
    let archive = downloads.join(format!("{}-portable.{extension}", ctx.recipe.id));
    ensure_archive(&url, &archive, source.sha256.as_deref(), log)?;

    if app_dir.exists() {
        fs::remove_dir_all(app_dir)
            .map_err(|err| format!("Failed to replace the portable bundle: {err}"))?;
    }
    fs::create_dir_all(app_dir)
        .map_err(|err| format!("Failed to create the app directory: {err}"))?;
    extract(&archive, app_dir)?;
    let _ = fs::remove_file(&archive);

    let app = installed(
        ctx,
        "portable".to_string(),
        app_dir.to_string_lossy().to_string(),
    );
    log.log(format!("Installed {} portable bundle.", ctx.recipe.name));
    Ok(app)
}

fn install_container(
    ctx: &MethodContext<'_>,
    log: &mut JobLogger,
) -> Result<InstalledApp, String> {
    let image = ctx
        .method
        .image
        .as_ref()
        .ok_or_else(|| "Container method has no image.".to_string())?;
    let runtime = container_runtime(ctx.method)?;
    let image_ref = container_image(image)?;
    run_command(
        &[runtime.clone(), "pull".to_string(), image_ref.clone()],
        None,
        &HashMap::new(),
        log,
    )?;
    let name = container_name(&ctx.recipe.id);
    let _ = run_command(
        &[runtime.clone(), "rm".to_string(), "-f".to_string(), name.clone()],
        None,
        &HashMap::new(),
        log,
    );
    let command = container_run_command(ctx.method, &runtime, &name, &image_ref);
    run_command(&command, None, &HashMap::new(), log)?;
    let app = installed(ctx, image_ref.clone(), name.clone());
    wait_for_health(ctx, Some(&app), log, Duration::from_secs(30))?;
    log.log(format!("Started container {name}."));
    Ok(app)
}

fn install_package(
    ctx: &MethodContext<'_>,
    log: &mut JobLogger,
) -> Result<InstalledApp, String> {
    let package = ctx
        .method
        .package
        .as_ref()
        .ok_or_else(|| "Package method has no package section.".to_string())?;
    let command = manager_install(
        &package.manager,
        &package.package,
        package.version.as_deref(),
        ctx.method.elevation,
    );
    run_command(&command, None, &HashMap::new(), log)?;
    let version = manager_version(&package.manager, &package.package)
        .unwrap_or_else(|| package.version.clone().unwrap_or_else(|| "unknown".to_string()));
    log.log(format!("Installed {} through {}.", package.package, package.manager));
    Ok(installed(ctx, version, package.package.clone()))
}

fn install_language(
    ctx: &MethodContext<'_>,
    app_dir: &Path,
    log: &mut JobLogger,
) -> Result<InstalledApp, String> {
    let language = ctx
        .method
        .language
        .as_ref()
        .ok_or_else(|| "Language method has no language section.".to_string())?;
    fs::create_dir_all(app_dir)
        .map_err(|err| format!("Failed to create the app directory: {err}"))?;
    let env_dir = app_dir.join(".venv");
    match language.ecosystem.as_str() {
        "python" => {
            let manager = language.manager.as_deref().unwrap_or("pip");
            if manager == "uv" && probe::find_in_path("uv").is_some() {
                run_command(
                    &[
                        "uv".to_string(),
                        "venv".to_string(),
                        env_dir.to_string_lossy().to_string(),
                    ],
                    None,
                    &HashMap::new(),
                    log,
                )?;
            } else {
                run_command(
                    &[
                        "python3".to_string(),
                        "-m".to_string(),
                        "venv".to_string(),
                        env_dir.to_string_lossy().to_string(),
                    ],
                    None,
                    &HashMap::new(),
                    log,
                )?;
            }
            let mut command = if manager == "uv" && probe::find_in_path("uv").is_some() {
                vec![
                    "uv".to_string(),
                    "pip".to_string(),
                    "install".to_string(),
                    "--python".to_string(),
                    env_dir.join("bin").join("python").to_string_lossy().to_string(),
                ]
            } else {
                vec![
                    env_dir.join("bin").join("pip").to_string_lossy().to_string(),
                    "install".to_string(),
                ]
            };
            if let Some(index) = &language.index {
                command.push("--index-url".to_string());
                command.push(index.clone());
            }
            if let Some(index) = &language.extra_index {
                command.push("--extra-index-url".to_string());
                command.push(index.clone());
            }
            command.push(match &language.version {
                Some(version) => format!("{}=={}", language.package, version),
                None => language.package.clone(),
            });
            run_command(&command, None, &HashMap::new(), log)?;
        }
        "npm" => {
            let mut command = vec![
                "npm".to_string(),
                "install".to_string(),
                "--prefix".to_string(),
                app_dir.to_string_lossy().to_string(),
            ];
            command.push(match &language.version {
                Some(version) => format!("{}@{}", language.package, version),
                None => language.package.clone(),
            });
            run_command(&command, None, &HashMap::new(), log)?;
        }
        "cargo" => {
            let mut command = vec![
                "cargo".to_string(),
                "install".to_string(),
                "--root".to_string(),
                app_dir.to_string_lossy().to_string(),
            ];
            if let Some(version) = &language.version {
                command.push("--version".to_string());
                command.push(version.clone());
            }
            command.push(language.package.clone());
            run_command(&command, None, &HashMap::new(), log)?;
        }
        "go" => {
            let version = language.version.clone().unwrap_or_else(|| "latest".to_string());
            let command = vec![
                "go".to_string(),
                "install".to_string(),
                format!("{}@{}", language.package, version),
            ];
            let mut env = HashMap::new();
            env.insert(
                "GOBIN".to_string(),
                app_dir.join("bin").to_string_lossy().to_string(),
            );
            run_command(&command, None, &env, log)?;
        }
        other => return Err(format!("Unsupported language ecosystem '{other}'.")),
    }
    let version = language
        .version
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    log.log(format!("Installed {} {}.", language.package, version));
    Ok(installed(ctx, version, app_dir.to_string_lossy().to_string()))
}

fn install_script(
    ctx: &MethodContext<'_>,
    app_dir: &Path,
    log: &mut JobLogger,
) -> Result<InstalledApp, String> {
    let script = ctx
        .method
        .script
        .as_ref()
        .ok_or_else(|| "Script method has no script section.".to_string())?;
    fs::create_dir_all(app_dir)
        .map_err(|err| format!("Failed to create the app directory: {err}"))?;
    let downloads = probe::downloads_dir(ctx.app_data);
    fs::create_dir_all(&downloads)
        .map_err(|err| format!("Failed to create download directory: {err}"))?;
    let path = downloads.join(format!("{}-install.sh", ctx.recipe.id));
    ensure_archive(&script.url, &path, script.sha256.as_deref(), log)?;
    run_command(
        &[
            "sh".to_string(),
            path.to_string_lossy().to_string(),
        ],
        Some(app_dir),
        &service_env(ctx.method),
        log,
    )?;
    let version = if let Some(probe) = &script.probe {
        run_command(probe, Some(app_dir), &HashMap::new(), log)
            .ok()
            .and_then(|output| output.lines().next().map(|line| line.trim().to_string()))
            .unwrap_or_else(|| "unknown".to_string())
    } else {
        "unknown".to_string()
    };
    log.log(format!("Install script finished ({version})."));
    Ok(installed(ctx, version, app_dir.to_string_lossy().to_string()))
}

fn install_source(
    ctx: &MethodContext<'_>,
    app_dir: &Path,
    log: &mut JobLogger,
) -> Result<InstalledApp, String> {
    let source = ctx
        .method
        .source
        .as_ref()
        .ok_or_else(|| "Source method has no source.".to_string())?;
    let git = source
        .git
        .as_ref()
        .ok_or_else(|| "Source method has no git URL.".to_string())?;
    let reference = source
        .git_ref
        .as_ref()
        .ok_or_else(|| "Source method has no pinned ref.".to_string())?;
    let build = source
        .build
        .as_ref()
        .ok_or_else(|| "Source method has no build section.".to_string())?;
    if app_dir.exists() {
        fs::remove_dir_all(app_dir)
            .map_err(|err| format!("Failed to clear the source directory: {err}"))?;
    }
    fs::create_dir_all(app_dir)
        .map_err(|err| format!("Failed to create the source directory: {err}"))?;
    let checkout = app_dir.join("src");
    let cloned = run_command(
        &[
            "git".to_string(),
            "clone".to_string(),
            "--depth".to_string(),
            "1".to_string(),
            "--branch".to_string(),
            reference.clone(),
            git.clone(),
            checkout.to_string_lossy().to_string(),
        ],
        None,
        &HashMap::new(),
        log,
    );
    if cloned.is_err() {
        let _ = fs::remove_dir_all(&checkout);
        run_command(
            &[
                "git".to_string(),
                "clone".to_string(),
                git.clone(),
                checkout.to_string_lossy().to_string(),
            ],
            None,
            &HashMap::new(),
            log,
        )?;
        run_command(
            &[
                "git".to_string(),
                "-C".to_string(),
                checkout.to_string_lossy().to_string(),
                "checkout".to_string(),
                reference.clone(),
            ],
            None,
            &HashMap::new(),
            log,
        )?;
    }
    for command in &build.commands {
        let command = expand_paths_in_command(command, app_dir, &checkout);
        run_command(&command, Some(&checkout), &HashMap::new(), log)?;
    }
    log.log(format!("Built source at {reference}."));
    Ok(installed(
        ctx,
        reference.clone(),
        app_dir.to_string_lossy().to_string(),
    ))
}

fn install_vcs(
    ctx: &MethodContext<'_>,
    app_dir: &Path,
    log: &mut JobLogger,
) -> Result<InstalledApp, String> {
    let source = ctx
        .method
        .source
        .as_ref()
        .ok_or_else(|| "VCS method has no source.".to_string())?;
    let git = source
        .git
        .as_ref()
        .ok_or_else(|| "VCS method has no git URL.".to_string())?;
    let reference = source
        .git_ref
        .as_ref()
        .ok_or_else(|| "VCS method has no pinned ref.".to_string())?;
    fs::create_dir_all(app_dir)
        .map_err(|err| format!("Failed to create the app directory: {err}"))?;
    if let Some(language) = &ctx.method.language {
        match language.ecosystem.as_str() {
            "python" => {
                let env = app_dir.join(".venv");
                run_command(
                    &[
                        "python3".to_string(),
                        "-m".to_string(),
                        "venv".to_string(),
                        env.to_string_lossy().to_string(),
                    ],
                    None,
                    &HashMap::new(),
                    log,
                )?;
                run_command(
                    &[
                        env.join("bin").join("pip").to_string_lossy().to_string(),
                        "install".to_string(),
                        format!("{} @ git+{}@{}", language.package, git, reference),
                    ],
                    None,
                    &HashMap::new(),
                    log,
                )?;
            }
            "cargo" => {
                run_command(
                    &[
                        "cargo".to_string(),
                        "install".to_string(),
                        "--root".to_string(),
                        app_dir.to_string_lossy().to_string(),
                        "--git".to_string(),
                        git.clone(),
                        "--tag".to_string(),
                        reference.clone(),
                        language.package.clone(),
                    ],
                    None,
                    &HashMap::new(),
                    log,
                )?;
            }
            "npm" => {
                run_command(
                    &[
                        "npm".to_string(),
                        "install".to_string(),
                        "--prefix".to_string(),
                        app_dir.to_string_lossy().to_string(),
                        format!("git+{}#{}", git, reference),
                    ],
                    None,
                    &HashMap::new(),
                    log,
                )?;
            }
            other => return Err(format!("Unsupported VCS ecosystem '{other}'.")),
        }
    } else if let Some(package) = &ctx.method.package {
        run_command(
            &[
                "cargo".to_string(),
                "install".to_string(),
                "--root".to_string(),
                app_dir.to_string_lossy().to_string(),
                "--git".to_string(),
                git.clone(),
                "--tag".to_string(),
                reference.clone(),
                package.package.clone(),
            ],
            None,
            &HashMap::new(),
            log,
        )?;
    }
    log.log(format!("Installed from git ref {reference}."));
    Ok(installed(
        ctx,
        reference.clone(),
        app_dir.to_string_lossy().to_string(),
    ))
}

fn install_universal(
    ctx: &MethodContext<'_>,
    app_dir: &Path,
    log: &mut JobLogger,
) -> Result<InstalledApp, String> {
    let universal = ctx
        .method
        .universal
        .as_ref()
        .ok_or_else(|| "Universal method has no universal section.".to_string())?;
    let source = universal_source(universal)?;
    fs::create_dir_all(app_dir)
        .map_err(|err| format!("Failed to create the app directory: {err}"))?;
    match universal.format.as_str() {
        "appimage" => {
            let path = app_dir.join(APPIMAGE_FILE);
            ensure_archive(&source, &path, None, log)?;
            let mut permissions = fs::metadata(&path)
                .map_err(|err| format!("Failed to read AppImage metadata: {err}"))?
                .permissions();
            use std::os::unix::fs::PermissionsExt;
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions)
                .map_err(|err| format!("Failed to make AppImage executable: {err}"))?;
        }
        "flatpak" => {
            let user_scope = match universal.scope {
                Some(UniversalScope::User) => true,
                Some(UniversalScope::System) => false,
                // Keep the historical behavior for recipes that predate `scope`.
                None => is_url(&source),
            };
            let mut command = vec!["flatpak".to_string(), "install".to_string()];
            if user_scope {
                command.push("--user".to_string());
            }
            command.push("-y".to_string());
            command.push("--noninteractive".to_string());
            command.push(if is_url(&source) {
                download_universal(ctx, universal, &source, "flatpak", log)?
                    .to_string_lossy()
                    .to_string()
            } else {
                source.clone()
            });
            run_command(&command, None, &HashMap::new(), log)?;
        }
        "snap" => {
            let mut command = vec!["snap".to_string(), "install".to_string()];
            if is_url(&source) {
                command.push("--dangerous".to_string());
                command.push(
                    download_universal(ctx, universal, &source, "snap", log)?
                        .to_string_lossy()
                        .to_string(),
                );
            } else {
                command.push(source.clone());
            }
            run_command(
                &elevate(command, ctx.method.elevation),
                None,
                &HashMap::new(),
                log,
            )?;
        }
        "deb" => {
            let bundle = download_universal(ctx, universal, &source, "deb", log)?;
            let command = manager_install(
                "apt-get",
                &bundle.to_string_lossy(),
                None,
                ctx.method.elevation,
            );
            run_command(&command, None, &HashMap::new(), log)?;
        }
        "rpm" => {
            let bundle = download_universal(ctx, universal, &source, "rpm", log)?;
            let command = manager_install(
                "dnf",
                &bundle.to_string_lossy(),
                None,
                ctx.method.elevation,
            );
            run_command(&command, None, &HashMap::new(), log)?;
        }
        "nix" => {
            run_command(
                &[
                    "nix".to_string(),
                    "profile".to_string(),
                    "install".to_string(),
                    source.clone(),
                ],
                None,
                &HashMap::new(),
                log,
            )?;
        }
        other => return Err(format!("Unsupported universal format '{other}'.")),
    }
    log.log(format!("Installed {} via {}.", ctx.recipe.name, universal.format));
    Ok(installed(
        ctx,
        source,
        app_dir.to_string_lossy().to_string(),
    ))
}

fn universal_source(universal: &crate::catalog::UniversalSpec) -> Result<String, String> {
    if let (Some(repo), Some(asset)) = (&universal.repo, &universal.asset) {
        let release = fetch_latest_release(repo, asset)?;
        let version = normalize_version(&release.tag)?;
        let name = asset.replace("{version}", &version);
        return release
            .assets
            .iter()
            .find(|candidate| candidate.name == name)
            .map(|candidate| candidate.url.clone())
            .ok_or_else(|| format!("Release {version} does not include '{name}'."));
    }
    Ok(universal.reference.clone())
}

fn is_url(value: &str) -> bool {
    value.starts_with("https://") || value.starts_with("http://")
}

fn download_universal(
    ctx: &MethodContext<'_>,
    universal: &crate::catalog::UniversalSpec,
    source: &str,
    suffix: &str,
    log: &mut JobLogger,
) -> Result<std::path::PathBuf, String> {
    let downloads = probe::downloads_dir(ctx.app_data);
    fs::create_dir_all(&downloads)
        .map_err(|err| format!("Failed to create download directory: {err}"))?;
    let path = downloads.join(format!(
        "{}-{}-{}.{}",
        ctx.recipe.id, ctx.method.id, universal.format, suffix
    ));
    ensure_archive(source, &path, None, log)?;
    Ok(path)
}

fn elevate(mut command: Vec<String>, elevation: bool) -> Vec<String> {
    if elevation && unsafe { libc::geteuid() } != 0 {
        command.insert(0, "sudo".to_string());
        command.insert(1, "-n".to_string());
    }
    command
}

fn installed(ctx: &MethodContext<'_>, version: String, install_dir: String) -> InstalledApp {
    let provenance = serde_json::json!({
        "methodId": ctx.method.id,
        "kind": ctx.method.kind.as_str(),
        "platform": ctx.platform,
        "source": ctx.method.source,
        "image": ctx.method.image,
        "package": ctx.method.package,
        "language": ctx.method.language,
        "script": ctx.method.script,
        "universal": ctx.method.universal,
    });
    InstalledApp {
        app_id: ctx.recipe.id.clone(),
        version,
        install_dir,
        method: ctx.method.kind.as_str().to_string(),
        state: "stopped".to_string(),
        managed: true,
        method_id: Some(ctx.method.id.clone()),
        method_kind: Some(ctx.method.kind.as_str().to_string()),
        provenance_json: Some(provenance.to_string()),
        bom_path: None,
    }
}

fn verify_binary(ctx: &MethodContext<'_>, app: &InstalledApp, log: &mut JobLogger) -> Result<(), String> {
    // Recipes without a managed service have no command to probe; skipping
    // verification must not fail the install.
    let Some(service_command) = ctx.method.start_command() else {
        return Ok(());
    };
    let command = expand_command(
        service_command,
        app,
        &probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id),
    );
    let output = run_command(
        &[command[0].clone(), "--version".to_string()],
        None,
        &HashMap::new(),
        log,
    )?;
    log.log(format!("Version check: {}", output.trim()));
    Ok(())
}

fn expand_command(command: &[String], record: &InstalledApp, app_dir: &Path) -> Vec<String> {
    command
        .iter()
        .map(|part| {
            part.replace("{install_dir}", &record.install_dir)
                .replace("{app_dir}", &app_dir.to_string_lossy())
                .replace("{env}", &app_dir.join(".venv").to_string_lossy())
        })
        .collect()
}

fn expand_paths_in_command(command: &[String], app_dir: &Path, checkout: &Path) -> Vec<String> {
    command
        .iter()
        .map(|part| {
            part.replace("{app_dir}", &app_dir.to_string_lossy())
                .replace("{source_dir}", &checkout.to_string_lossy())
        })
        .collect()
}

fn expand_path(path: &str, record: &InstalledApp, app_dir: &Path) -> PathBuf {
    PathBuf::from(
        path.replace("{install_dir}", &record.install_dir)
            .replace("{app_dir}", &app_dir.to_string_lossy()),
    )
}

fn service_env(method: &Method) -> HashMap<String, String> {
    method
        .service
        .as_ref()
        .map(|service| service.env.clone())
        .unwrap_or_default()
}

fn check_health(health: &HealthCheck, ctx: &MethodContext<'_>, record: &InstalledApp) -> bool {
    match health {
        HealthCheck::Http { url } => health_http(url),
        HealthCheck::Port { port } => TcpStream::connect(("127.0.0.1", *port)).is_ok(),
        HealthCheck::Exec { command } => {
            let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
            let command = expand_command(command, record, &app_dir);
            run_exec_health(&command, &service_env(ctx.method))
        }
        HealthCheck::ExecOutput { command, contains } => {
            let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
            let command = expand_command(command, record, &app_dir);
            run_exec_health_output(&command, &service_env(ctx.method), contains)
        }
        HealthCheck::Process | HealthCheck::None => true,
    }
}

fn run_exec_health(command: &[String], env: &HashMap<String, String>) -> bool {
    if command.is_empty() {
        return false;
    }
    Command::new(&command[0])
        .args(&command[1..])
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn run_exec_health_output(
    command: &[String],
    env: &HashMap<String, String>,
    contains: &str,
) -> bool {
    if command.is_empty() || contains.trim().is_empty() {
        return false;
    }
    let Ok(output) = Command::new(&command[0])
        .args(&command[1..])
        .envs(env)
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text.to_ascii_lowercase()
        .contains(&contains.to_ascii_lowercase())
}

fn health_http(url: &str) -> bool {
    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(1))
        .build()
    else {
        return false;
    };
    client
        .get(url)
        .send()
        .map(|response| response.status().is_success())
        .unwrap_or(false)
}

fn wait_for_health(
    ctx: &MethodContext<'_>,
    record: Option<&InstalledApp>,
    log: &mut JobLogger,
    timeout: Duration,
) -> Result<(), String> {
    let health = ctx.method.effective_health();
    if !health.is_active() {
        return Ok(());
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let ok = match (&health, record) {
            (HealthCheck::Http { url }, _) => health_http(url),
            (HealthCheck::Port { port }, _) => {
                TcpStream::connect(("127.0.0.1", *port)).is_ok()
            }
            (HealthCheck::Exec { .. } | HealthCheck::ExecOutput { .. }, Some(record)) => {
                check_health(&health, ctx, record)
            }
            (HealthCheck::Exec { command }, None) => {
                run_exec_health(command, &service_env(ctx.method))
            }
            (HealthCheck::ExecOutput { command, contains }, None) => {
                run_exec_health_output(command, &service_env(ctx.method), contains)
            }
            _ => true,
        };
        if ok {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    log.log("Health check timed out.");
    Err(format!(
        "{} did not become healthy within {} seconds using its {} health check.",
        ctx.recipe.name,
        timeout.as_secs(),
        health.label()
    ))
}

fn write_pid(app_data: &Path, app_id: &str, pid: i32) -> Result<(), String> {
    let path = probe::pid_path(app_data, app_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create run directory: {err}"))?;
    }
    fs::write(&path, format!("{pid}\n"))
        .map_err(|err| format!("Failed to record process id: {err}"))
}

fn read_pid(app_data: &Path, app_id: &str) -> Option<i32> {
    fs::read_to_string(probe::pid_path(app_data, app_id))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Removes a PID file only when it still belongs to the process that exited,
/// so a newly started process is never hidden by an old waiter.
fn clear_pid_if_matches(app_data: &Path, app_id: &str, pid: i32) {
    if read_pid(app_data, app_id) == Some(pid) {
        let _ = fs::remove_file(probe::pid_path(app_data, app_id));
    }
}

fn process_alive(pid: i32) -> bool {
    pid > 0 && unsafe { libc::kill(pid, 0) == 0 }
}

pub fn read_bom(app_data: &Path, app_id: &str) -> Result<Bom, String> {
    let path = probe::bom_path(app_data, app_id);
    let content = fs::read_to_string(&path)
        .map_err(|err| format!("Failed to read the BOM at {}: {err}", path.display()))?;
    serde_json::from_str(&content).map_err(|err| format!("Failed to parse the BOM: {err}"))
}

fn write_bom(app_data: &Path, bom: &Bom) -> Result<String, String> {
    let path = probe::bom_path(app_data, &bom.app_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create the BOM directory: {err}"))?;
    }
    let content = serde_json::to_vec_pretty(bom)
        .map_err(|err| format!("Failed to serialize the BOM: {err}"))?;
    fs::write(&path, content).map_err(|err| format!("Failed to write the BOM: {err}"))?;
    Ok(path.to_string_lossy().to_string())
}

fn container_runtime(method: &Method) -> Result<String, String> {
    let requested = method
        .image
        .as_ref()
        .and_then(|image| image.runtime.as_deref())
        .unwrap_or("auto");
    if requested != "auto" {
        return Ok(requested.to_string());
    }
    for runtime in ["docker", "podman"] {
        if probe::find_in_path(runtime).is_some() {
            return Ok(runtime.to_string());
        }
    }
    Err("No container runtime (docker or podman) is available.".to_string())
}

fn container_name(app_id: &str) -> String {
    format!("easyai-{app_id}")
}

fn container_image(image: &crate::catalog::ImageSpec) -> Result<String, String> {
    if let Some(digest) = &image.digest {
        Ok(format!("{}@{}", image.image, digest))
    } else if let Some(tag) = &image.tag {
        Ok(format!("{}:{}", image.image, tag))
    } else {
        Err("Container image has no tag or digest.".to_string())
    }
}

fn container_run_command(
    method: &Method,
    runtime: &str,
    name: &str,
    image: &str,
) -> Vec<String> {
    let image_spec = method.image.as_ref().expect("validated container method");
    let mut command = vec![
        runtime.to_string(),
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        name.to_string(),
    ];
    if let Some(restart) = &image_spec.restart {
        command.push("--restart".to_string());
        command.push(restart.clone());
    }
    for port in &image_spec.ports {
        command.push("-p".to_string());
        command.push(port.clone());
    }
    for volume in &image_spec.volumes {
        command.push("-v".to_string());
        command.push(volume.clone());
    }
    for (key, value) in &image_spec.env {
        command.push("-e".to_string());
        command.push(format!("{key}={value}"));
    }
    if image_spec.gpu.as_deref() == Some("auto") || image_spec.gpu.as_deref() == Some("cuda") {
        if runtime == "podman" {
            command.push("--device".to_string());
            command.push("nvidia.com/gpu=all".to_string());
        } else {
            command.push("--gpus".to_string());
            command.push("all".to_string());
        }
    }
    command.push(image.to_string());
    command
}

fn manager_install(
    manager: &str,
    package: &str,
    version: Option<&str>,
    elevation: bool,
) -> Vec<String> {
    let mut command = match manager {
        "brew" => vec!["brew".to_string(), "install".to_string(), package.to_string()],
        "winget" => vec![
            "winget".to_string(),
            "install".to_string(),
            "--id".to_string(),
            package.to_string(),
            "--exact".to_string(),
            "--silent".to_string(),
        ],
        "apt" | "apt-get" => vec!["apt-get".to_string(), "install".to_string(), "-y".to_string(), package.to_string()],
        "dnf" | "rpm" => vec!["dnf".to_string(), "install".to_string(), "-y".to_string(), package.to_string()],
        "pacman" => vec!["pacman".to_string(), "-S".to_string(), "--noconfirm".to_string(), package.to_string()],
        _ => vec![manager.to_string(), "install".to_string(), package.to_string()],
    };
    if let Some(version) = version {
        if manager == "brew" && command.len() >= 3 {
            command[2] = format!("{package}@{version}");
        }
    }
    if elevation && unsafe { libc::geteuid() } != 0 {
        command.insert(0, "sudo".to_string());
        command.insert(1, "-n".to_string());
    }
    command
}

fn manager_uninstall(manager: &str, package: &str, elevation: bool) -> Vec<String> {
    let mut command = match manager {
        "brew" => vec!["brew".to_string(), "uninstall".to_string(), package.to_string()],
        "winget" => vec![
            "winget".to_string(),
            "uninstall".to_string(),
            "--id".to_string(),
            package.to_string(),
            "--exact".to_string(),
            "--silent".to_string(),
        ],
        "apt" | "apt-get" => vec!["apt-get".to_string(), "remove".to_string(), "-y".to_string(), package.to_string()],
        "dnf" | "rpm" => vec!["dnf".to_string(), "remove".to_string(), "-y".to_string(), package.to_string()],
        "pacman" => vec!["pacman".to_string(), "-Rns".to_string(), "--noconfirm".to_string(), package.to_string()],
        _ => vec![manager.to_string(), "uninstall".to_string(), package.to_string()],
    };
    if elevation && unsafe { libc::geteuid() } != 0 {
        command.insert(0, "sudo".to_string());
        command.insert(1, "-n".to_string());
    }
    command
}

fn manager_version(manager: &str, package: &str) -> Option<String> {
    let output = match manager {
        "brew" => Command::new("brew").args(["list", "--versions", package]).output().ok()?,
        "winget" => Command::new("winget").args(["list", "--id", package, "--exact"]).output().ok()?,
        "apt" | "apt-get" => Command::new("dpkg-query").args(["-W", "-f=${Version}", package]).output().ok()?,
        "dnf" | "rpm" => Command::new("rpm").args(["-q", "--qf", "%{VERSION}", package]).output().ok()?,
        "pacman" => Command::new("pacman").args(["-Q", package]).output().ok()?,
        _ => return None,
    };
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        return None;
    }
    match manager {
        "brew" => text.split_whitespace().nth(1).map(str::to_string).or(Some(text)),
        "pacman" => text.split_whitespace().nth(1).map(str::to_string),
        _ => Some(text),
    }
}

fn run_command(
    args: &[String],
    cwd: Option<&Path>,
    env: &HashMap<String, String>,
    log: &mut JobLogger,
) -> Result<String, String> {
    if args.is_empty() {
        return Err("Empty command.".to_string());
    }
    log.log(format!("$ {}", args.join(" ")));
    let started = Instant::now();
    let mut command = Command::new(&args[0]);
    command.args(&args[1..]);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    if !env.is_empty() {
        command.envs(env);
    }
    let output = command
        .output()
        .map_err(|err| format!("Failed to run '{}': {err}", args[0]))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    for line in stdout.lines().chain(stderr.lines()) {
        log.log(line);
    }
    let code = output
        .status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "signal".to_string());
    log.log(format!(
        "Exited with {code} in {:.1}s.",
        started.elapsed().as_secs_f64()
    ));
    if !output.status.success() {
        return Err(format!(
            "Command failed ({}): {}",
            output.status,
            args.join(" ")
        ));
    }
    Ok(stdout)
}

fn ensure_archive(
    url: &str,
    path: &Path,
    expected_sha256: Option<&str>,
    log: &mut JobLogger,
) -> Result<(), String> {
    if path.exists() {
        if let Some(expected) = expected_sha256 {
            if file_sha256(path)? == expected {
                log.log("Using the previously downloaded archive.");
                return Ok(());
            }
        }
    }
    log.log(format!("Downloading {url}"));
    let client = reqwest::blocking::Client::builder()
        .user_agent("EasyAI/0.1")
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|err| format!("Failed to create HTTP client: {err}"))?;
    let mut response = client
        .get(url)
        .send()
        .map_err(|err| format!("Download failed: {err}"))?;
    if !response.status().is_success() {
        return Err(format!("Download failed: server returned {}.", response.status()));
    }
    let mut file = File::create(path)
        .map_err(|err| format!("Failed to create {}: {err}", path.display()))?;
    io::copy(&mut response, &mut file)
        .map_err(|err| format!("Failed to write {}: {err}", path.display()))?;
    if let Some(expected) = expected_sha256 {
        let actual = file_sha256(path)?;
        if actual != expected {
            let _ = fs::remove_file(path);
            return Err("Downloaded artifact checksum does not match the recipe.".to_string());
        }
    }
    Ok(())
}

fn file_sha256(path: &Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|err| format!("Failed to open {}: {err}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|err| format!("Failed to read {}: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn extract(archive: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir_all(destination)
        .map_err(|err| format!("Failed to create extraction directory: {err}"))?;
    let name = archive
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if name.ends_with(".zip") {
        let file = File::open(archive)
            .map_err(|err| format!("Failed to open archive: {err}"))?;
        let mut zip = zip::ZipArchive::new(file)
            .map_err(|err| format!("Failed to read zip archive: {err}"))?;
        for index in 0..zip.len() {
            let mut entry = zip
                .by_index(index)
                .map_err(|err| format!("Failed to read zip entry: {err}"))?;
            let Some(out) = entry.enclosed_name().map(|name| destination.join(name)) else {
                continue;
            };
            if entry.is_dir() {
                fs::create_dir_all(&out)
                    .map_err(|err| format!("Failed to create directory: {err}"))?;
            } else {
                if let Some(parent) = out.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|err| format!("Failed to create directory: {err}"))?;
                }
                let mut output = File::create(&out)
                    .map_err(|err| format!("Failed to create {}: {err}", out.display()))?;
                io::copy(&mut entry, &mut output)
                    .map_err(|err| format!("Failed to extract {}: {err}", out.display()))?;
                #[cfg(unix)]
                if let Some(mode) = entry.unix_mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(
                        &out,
                        fs::Permissions::from_mode(mode),
                    );
                }
            }
        }
        return Ok(());
    }
    if name.ends_with(".7z") {
        sevenz_rust::decompress_file(archive, destination)
            .map_err(|err| format!("Failed to extract 7z archive: {err}"))?;
        return Ok(());
    }
    let file = File::open(archive)
        .map_err(|err| format!("Failed to open archive: {err}"))?;
    if name.ends_with(".zst") {
        let decoder = zstd::stream::read::Decoder::new(file)
            .map_err(|err| format!("Failed to read zstd archive: {err}"))?;
        let mut archive = tar::Archive::new(decoder);
        archive
            .unpack(destination)
            .map_err(|err| format!("Failed to extract archive: {err}"))
    } else if name.ends_with(".tar") {
        let mut archive = tar::Archive::new(file);
        archive
            .unpack(destination)
            .map_err(|err| format!("Failed to extract archive: {err}"))
    } else {
        let decoder = flate2::read::GzDecoder::new(file);
        let mut archive = tar::Archive::new(decoder);
        archive
            .unpack(destination)
            .map_err(|err| format!("Failed to extract archive: {err}"))
    }
}

#[derive(Debug)]
struct Release {
    tag: String,
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug)]
struct ReleaseAsset {
    name: String,
    url: String,
}

fn fetch_latest_release(repo: &str, asset_template: &str) -> Result<Release, String> {
    // Pick up proxy settings configured after startup before the first request
    // of an install job.
    crate::proxy::init();
    match fetch_latest_release_api(repo) {
        Ok(release) => Ok(release),
        Err(api_error) => fetch_latest_release_web(repo, asset_template).map_err(|web_error| {
            format!(
                "{api_error} The github.com fallback also failed: {web_error}. Check the network or proxy settings."
            )
        }),
    }
}

fn fetch_latest_release_api(repo: &str) -> Result<Release, String> {
    #[derive(serde::Deserialize)]
    struct ApiRelease {
        tag_name: String,
        assets: Vec<ApiAsset>,
    }
    #[derive(serde::Deserialize)]
    struct ApiAsset {
        name: String,
        browser_download_url: String,
    }
    let client = reqwest::blocking::Client::builder()
        .user_agent("EasyAI/0.1")
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|err| format!("Failed to create HTTP client: {err}"))?;
    let response = client
        .get(format!("https://api.github.com/repos/{repo}/releases/latest"))
        .send()
        .map_err(|err| format!("Could not reach GitHub: {err}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "GitHub release lookup failed for {repo} ({}).",
            response.status()
        ));
    }
    let release: ApiRelease = response
        .json()
        .map_err(|err| format!("Invalid release metadata: {err}"))?;
    Ok(Release {
        tag: release.tag_name,
        assets: release
            .assets
            .into_iter()
            .map(|asset| ReleaseAsset {
                name: asset.name,
                url: asset.browser_download_url,
            })
            .collect(),
    })
}

/// Resolves the latest release through the public release page when the API is
/// unreachable. GitHub redirects `/releases/latest` to `/releases/tag/<tag>`,
/// which is enough to build the asset URL from the recipe's template.
fn fetch_latest_release_web(repo: &str, asset_template: &str) -> Result<Release, String> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("EasyAI/0.1")
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|err| format!("Failed to create HTTP client: {err}"))?;
    let response = client
        .get(format!("https://github.com/{repo}/releases/latest"))
        .send()
        .map_err(|err| format!("Could not reach GitHub: {err}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "GitHub release page returned {}.",
            response.status()
        ));
    }
    let tag = release_tag_from_url(response.url())
        .ok_or_else(|| "GitHub did not redirect to a release tag.".to_string())?;
    let version = normalize_version(&tag)?;
    let name = asset_template.replace("{version}", &version);
    let url = format!("https://github.com/{repo}/releases/download/{tag}/{name}");
    Ok(Release {
        tag,
        assets: vec![ReleaseAsset { name, url }],
    })
}

fn release_tag_from_url(url: &reqwest::Url) -> Option<String> {
    let segments: Vec<&str> = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    let index = segments
        .windows(3)
        .position(|window| window[0] == "releases" && window[1] == "tag")?;
    segments.get(index + 2).map(|tag| tag.to_string())
}

fn normalize_version(tag: &str) -> Result<String, String> {
    let version = tag.trim().trim_start_matches(['v', 'V']);
    if version.is_empty()
        || !version
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
    {
        return Err(format!("The release tag '{tag}' is not a usable version."));
    }
    Ok(version.to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        classify_early_exit, container_image, container_run_command, exited_during_grace,
        expand_command, launch_executables, manager_install, manager_uninstall, read_bom,
        release_tag_from_url, resolve_start_command, run_exec_health_output, write_bom, Bom,
        EarlyExitKind, MethodContext,
    };
    use crate::catalog::{ImageSpec, Method, MethodKind, Recipe};
    use crate::db::InstalledApp;
    use serde_json::json;

    #[test]
    fn reads_the_release_tag_from_the_web_redirect() {
        let url = reqwest::Url::parse(
            "https://github.com/storytold/craft-anything/releases/tag/v0.6.1",
        )
        .unwrap();
        assert_eq!(release_tag_from_url(&url).as_deref(), Some("v0.6.1"));
        let repo_page =
            reqwest::Url::parse("https://github.com/storytold/craft-anything/releases")
                .unwrap();
        assert!(release_tag_from_url(&repo_page).is_none());
    }

    #[test]
    fn appimage_start_uses_the_installed_file() {
        let recipe: Recipe = serde_json::from_value(json!({
            "id": "demo",
            "name": "Demo",
            "platforms": ["linux-x86_64"],
            "methods": [{
                "id": "appimage",
                "kind": "universal",
                "when": { "os": ["linux"], "arch": ["x86_64"] },
                "source": { "repo": "owner/repo", "asset": { "linux-x86_64": "demo-{version}.AppImage" } },
                "version": { "type": "github-release", "repo": "owner/repo" },
                "uninstall": { "remove_paths": ["{app_dir}"] },
                "universal": { "format": "appimage", "ref": "demo-{version}.AppImage" }
            }]
        }))
        .unwrap();
        let method = &recipe.methods[0];
        let record = InstalledApp {
            app_id: "demo".to_string(),
            version: "1.0.0".to_string(),
            install_dir: "/tmp/easyai/apps/demo".to_string(),
            method: "universal".to_string(),
            state: "stopped".to_string(),
            managed: true,
            method_id: Some("appimage".to_string()),
            method_kind: Some("universal".to_string()),
            provenance_json: None,
            bom_path: None,
        };
        let ctx = MethodContext {
            recipe: &recipe,
            method,
            app_data: std::path::Path::new("/tmp/easyai"),
            install_root: None,
            platform: "linux-x86_64",
        };
        assert_eq!(
            resolve_start_command(&ctx, &record, None).unwrap(),
            vec!["/tmp/easyai/apps/demo/app.AppImage".to_string()]
        );
    }

    #[test]
    fn start_requires_an_explicit_contract() {
        let recipe: Recipe = serde_json::from_value(json!({
            "id": "demo",
            "name": "Demo",
            "platforms": ["linux-x86_64"]
        }))
        .unwrap();
        let method: Method = serde_json::from_value(json!({
            "id": "release",
            "kind": "release",
            "version": {"type": "github-release", "repo": "owner/repo"},
            "service": null,
            "manageable": false,
            "uninstall": {"keep_paths": []}
        }))
        .unwrap();
        let record = InstalledApp {
            app_id: "demo".to_string(),
            version: "1".to_string(),
            install_dir: "/tmp/demo".to_string(),
            method: "release".to_string(),
            state: "stopped".to_string(),
            managed: true,
            method_id: Some("release".to_string()),
            method_kind: Some("release".to_string()),
            provenance_json: None,
            bom_path: None,
        };
        let dir = std::env::temp_dir();
        let ctx = MethodContext {
            recipe: &recipe,
            method: &method,
            app_data: &dir,
            install_root: None,
            platform: "linux-x86_64",
        };
        // A bare executable is never guessed as a start command.
        assert!(resolve_start_command(&ctx, &record, None)
            .unwrap_err()
            .contains("no verified start command"));
        // An explicit override is expanded and accepted.
        let override_command = vec![
            "{install_dir}/demo".to_string(),
            "serve".to_string(),
        ];
        assert_eq!(
            resolve_start_command(&ctx, &record, Some(&override_command)).unwrap(),
            vec!["/tmp/demo/demo".to_string(), "serve".to_string()]
        );
    }

    #[test]
    fn early_exit_diagnosis_is_generic() {
        let ok = std::process::Command::new("true").status().unwrap();
        let failed = std::process::Command::new("sh")
            .args(["-c", "exit 2"])
            .status()
            .unwrap();
        let help = "Work with things.\n\nUSAGE\n  tool <command> <subcommand>\n\nFLAGS\n  --help\n";
        assert_eq!(classify_early_exit(ok, help), EarlyExitKind::OneShotCli);
        assert_eq!(classify_early_exit(ok, "done"), EarlyExitKind::Unknown);
        assert_eq!(classify_early_exit(failed, "boom"), EarlyExitKind::Crashed);
        assert_eq!(
            classify_early_exit(ok, "Not logged in, please log in first"),
            EarlyExitKind::AuthRequired
        );
        assert_eq!(
            classify_early_exit(
                failed,
                "The Multica daemon is running but no AI agent CLIs were detected. Please install at least one supported CLI."
            ),
            EarlyExitKind::PrerequisiteMissing
        );
    }

    #[test]
    fn exec_output_health_requires_matching_output() {
        let env = std::collections::HashMap::new();
        let running = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo running".to_string(),
        ];
        let stopped = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo stopped".to_string(),
        ];
        assert!(run_exec_health_output(&running, &env, "running"));
        assert!(!run_exec_health_output(&stopped, &env, "running"));
    }

    #[test]
fn detects_launch_binary_by_app_name() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!(
        "easyai-launch-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("BeefTV-linux")).unwrap();
    let binary = dir.join("BeefTV-linux/BeefTV");
    std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
    let mut permissions = std::fs::metadata(&binary).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&binary, permissions).unwrap();
    std::fs::write(dir.join("BeefTV-linux/README.md"), b"readme").unwrap();

    let executables = launch_executables(&dir, "BeefTV");
    assert!(executables[0].ends_with("BeefTV-linux/BeefTV"));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
    fn detects_a_process_that_exits_during_the_grace_period() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("sh")
            .args(["-c", "exit 3"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let status = exited_during_grace(&mut child, std::time::Duration::from_millis(500))
            .unwrap()
            .expect("the process should exit immediately");
        assert_eq!(status.code(), Some(3));
    }

    #[test]
    fn keeps_waiting_when_the_process_is_still_alive() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let status = exited_during_grace(&mut child, std::time::Duration::from_millis(100)).unwrap();
        assert!(status.is_none());
        let _ = child.kill();
        let _ = child.wait();
    }

    fn container_method() -> Method {
        serde_json::from_value(json!({
            "id": "container",
            "kind": "container",
            "image": {
                "image": "ollama/ollama",
                "tag": "latest",
                "runtime": "docker",
                "volumes": ["ollama:/root/.ollama"],
                "ports": ["11434:11434"],
                "env": {"OLLAMA_HOST": "127.0.0.1:11434"},
                "gpu": "auto",
                "restart": "unless-stopped"
            },
            "version": {"type": "image", "image": "ollama/ollama"},
            "uninstall": {"native": true}
        }))
        .unwrap()
    }

    #[test]
    fn builds_container_run_command() {
        let method = container_method();
        assert_eq!(method.kind, MethodKind::Container);
        let command = container_run_command(
            &method,
            "docker",
            "easyai-ollama",
            "ollama/ollama:latest",
        );
        let joined = command.join(" ");
        assert!(joined.contains("docker run -d --name easyai-ollama"));
        assert!(joined.contains("--restart unless-stopped"));
        assert!(joined.contains("-p 11434:11434"));
        assert!(joined.contains("-v ollama:/root/.ollama"));
        assert!(joined.contains("--gpus all"));
        assert!(joined.ends_with("ollama/ollama:latest"));
    }

    #[test]
    fn expands_placeholders() {
        let record = crate::db::InstalledApp {
            app_id: "demo".to_string(),
            version: "1".to_string(),
            install_dir: "/opt/demo".to_string(),
            method: "release".to_string(),
            state: "stopped".to_string(),
            managed: true,
            method_id: None,
            method_kind: None,
            provenance_json: None,
            bom_path: None,
        };
        assert_eq!(
            expand_command(
                &["{install_dir}/bin/demo".to_string(), "{app_dir}/x".to_string()],
                &record,
                std::path::Path::new("/data/demo")
            ),
            vec!["/opt/demo/bin/demo", "/data/demo/x"]
        );
    }

    #[test]
    fn builds_package_manager_commands() {
        assert_eq!(
            manager_install("brew", "ollama", None, false),
            vec!["brew", "install", "ollama"]
        );
        assert_eq!(
            manager_uninstall("winget", "Ollama.Ollama", false),
            vec![
                "winget",
                "uninstall",
                "--id",
                "Ollama.Ollama",
                "--exact",
                "--silent"
            ]
        );
        assert_eq!(
            manager_install("apt", "demo", None, false),
            vec!["apt-get", "install", "-y", "demo"]
        );
        assert_eq!(
            manager_uninstall("pacman", "demo", false),
            vec!["pacman", "-Rns", "--noconfirm", "demo"]
        );
    }

    #[test]
    fn pins_container_digest() {
        let spec: ImageSpec = serde_json::from_value(json!({
            "image": "demo/demo",
            "digest": "sha256:abc"
        }))
        .unwrap();
        assert_eq!(
            container_image(&spec).unwrap(),
            "demo/demo@sha256:abc"
        );
    }

    #[test]
    fn extracts_zip_and_tar_gz_archives() {
        let directory = std::env::temp_dir().join(format!(
            "easyai-extract-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();

        let zip_path = directory.join("bundle.zip");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("hello.txt", options).unwrap();
            use std::io::Write;
            writer.write_all(b"hello").unwrap();
            writer
                .start_file(
                    "bin/app",
                    zip::write::SimpleFileOptions::default().unix_permissions(0o755),
                )
                .unwrap();
            writer.write_all(b"#!/bin/sh\n").unwrap();
            writer.finish().unwrap();
        }
        let zip_out = directory.join("zip-out");
        super::extract(&zip_path, &zip_out).unwrap();
        assert_eq!(
            std::fs::read_to_string(zip_out.join("hello.txt")).unwrap(),
            "hello"
        );
        use std::os::unix::fs::PermissionsExt;
        assert!(
            std::fs::metadata(zip_out.join("bin/app"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111
                != 0
        );

        let tar_path = directory.join("bundle.tar.gz");
        {
            let file = std::fs::File::create(&tar_path).unwrap();
            let encoder =
                flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(5);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "hello.txt", &b"hello"[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let tar_out = directory.join("tar-out");
        super::extract(&tar_path, &tar_out).unwrap();
        assert_eq!(
            std::fs::read_to_string(tar_out.join("hello.txt")).unwrap(),
            "hello"
        );

        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn writes_a_bill_of_materials() {
        let directory = std::env::temp_dir().join(format!(
            "easyai-bom-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let bom = Bom {
            app_id: "demo".to_string(),
            method_id: "release".to_string(),
            paths: vec!["/tmp/demo".to_string()],
            services: vec!["demo.service".to_string()],
            env: vec!["DEMO=1".to_string()],
            commands: vec![vec!["demo".to_string(), "serve".to_string()]],
        };
        write_bom(&directory, &bom).unwrap();
        let parsed = read_bom(&directory, "demo").unwrap();
        assert_eq!(parsed.app_id, "demo");
        assert_eq!(parsed.method_id, "release");
        assert_eq!(parsed.paths, vec!["/tmp/demo"]);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
