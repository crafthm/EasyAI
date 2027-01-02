use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::net::TcpStream;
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
use crate::platform;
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

/// Install-time identity needed to uninstall formats whose on-disk artifact
/// name differs from the package/application identity.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredIdentity {
    format: Option<String>,
    package: Option<String>,
    manager: Option<String>,
    app_id: Option<String>,
}

impl StoredIdentity {
    fn is_empty(&self) -> bool {
        self.package.is_none() && self.app_id.is_none()
    }
}

pub fn install(ctx: &MethodContext<'_>, log: &mut JobLogger) -> Result<InstalledApp, String> {
    log.progress("Installing", "Preparing installation…", None, None);
    let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
    let app = match ctx.method.kind {
        MethodKind::Release => install_release(ctx, log)?,
        MethodKind::Portable => install_portable(ctx, &app_dir, log)?,
        MethodKind::Container => install_container(ctx, &app_dir, log)?,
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
        commands: ctx.method.all_commands().into_iter().cloned().collect(),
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
        if ctx.method.compose.is_some() {
            let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
            let file = compose_file_for_app_dir(ctx.method, &app_dir)?;
            let mut command = compose_base_command(&runtime, ctx.method, &ctx.recipe.id, &file);
            command.push("up".to_string());
            command.push("-d".to_string());
            if let Some(compose) = &ctx.method.compose {
                command.extend(compose.services.iter().cloned());
            }
            run_command(&command, None, &HashMap::new(), log)?;
            log.log("Compose project started.");
            return wait_for_health(ctx, None, log, Duration::from_secs(30));
        }
        run_command(
            &[
                runtime.clone(),
                "start".to_string(),
                container_name(&ctx.recipe.id),
            ],
            None,
            &HashMap::new(),
            log,
        )?;
        return wait_for_health(ctx, None, log, Duration::from_secs(30));
    }
    let command = resolve_start_command(ctx, record, launch_command)?;
    let logs = probe::logs_dir(ctx.app_data);
    fs::create_dir_all(&logs).map_err(|err| format!("Failed to create log directory: {err}"))?;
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
    platform::detach_process_group(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|err| command_error(&command[0], &err))?;
    let pid = child.id() as i32;
    if let Err(err) = wait_until_ready(ctx, record, log, &mut child, &service_log) {
        // A failed start must not leave a stray process group behind. Only
        // signal a live child, so a reused PID can never be targeted.
        if child.try_wait().ok().flatten().is_none() {
            platform::terminate_process_group(pid, true);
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
    if let Some(command) = ctx.method.launch_command() {
        return Ok(expand_command(command, record, &app_dir));
    }
    if let Some(executable) = ctx
        .method
        .language
        .as_ref()
        .and_then(|language| language.executable.as_ref())
    {
        return Ok(expand_command(
            std::slice::from_ref(executable),
            record,
            &app_dir,
        ));
    }
    if let Some(executable) = ctx.method.package_executable() {
        return Ok(expand_command(
            std::slice::from_ref(executable),
            record,
            &app_dir,
        ));
    }
    if ctx.method.is_appimage() {
        return Ok(vec![locate_appimage(ctx, &app_dir)?
            .to_string_lossy()
            .to_string()]);
    }
    if let Some(launch) = ctx
        .recipe
        .effective_usage(ctx.method)
        .and_then(|usage| usage.launch)
    {
        let command = split_launch_command(&launch.command);
        if !command.is_empty() {
            return Ok(expand_command(&command, record, &app_dir));
        }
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
    let settle = if active {
        Duration::ZERO
    } else {
        NO_HEALTH_SETTLE
    };
    let started = Instant::now();
    let mut exited: Option<ExitStatus> = None;
    let mut stable_since: Option<Instant> = None;

    loop {
        if exited.is_none() {
            exited = child.try_wait().map_err(|err| {
                format!("Failed to check whether {} started: {err}", ctx.recipe.name)
            })?;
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

fn diagnose_early_exit(ctx: &MethodContext<'_>, status: ExitStatus, service_log: &Path) -> String {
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
        scored.push((
            named * 1000 + path.components().count() as u32,
            path.to_path_buf(),
        ));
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
        } else if file_type.is_file() && platform::is_executable_file(&path) {
            visit(&path);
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
        if ctx.method.compose.is_some() {
            let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
            let file = compose_file_for_app_dir(ctx.method, &app_dir)?;
            let mut command = compose_base_command(&runtime, ctx.method, &ctx.recipe.id, &file);
            command.push("stop".to_string());
            run_command(&command, None, &HashMap::new(), log)?;
            log.log("Compose project stopped.");
            return Ok(());
        }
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
            platform::terminate_process_group(pid, false);
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline && process_alive(pid) {
                std::thread::sleep(Duration::from_millis(100));
            }
            if process_alive(pid) {
                platform::terminate_process_group(pid, true);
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
    let identity = stored_identity(record);

    if let Some(command) = &uninstall.command {
        let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
        let command = expand_command(command, record, &app_dir);
        run_command(&command, None, &HashMap::new(), log)?;
    }

    match ctx.method.kind {
        MethodKind::Container => uninstall_container(ctx, &uninstall.keep_paths, log)?,
        MethodKind::PackageManager => {
            if let Some(package) = &ctx.method.package {
                if package_is_present(&package.manager, &package.package, log)? {
                    let command =
                        manager_uninstall(&package.manager, &package.package, ctx.method.elevation);
                    run_command(&command, None, &HashMap::new(), log)?;
                } else {
                    log.log(format!(
                        "Package '{}' is already absent; skipping uninstall.",
                        package.package
                    ));
                }
            }
        }
        MethodKind::Universal => uninstall_universal(ctx, &identity, log)?,
        _ => {}
    }

    let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
    let keep_paths: Vec<PathBuf> = uninstall
        .keep_paths
        .iter()
        .map(|path| expand_path(path, record, &app_dir))
        .collect();
    for path in uninstall
        .remove_paths
        .iter()
        .map(|path| expand_path(path, record, &app_dir))
    {
        if keep_paths.iter().any(|keep| path_is_within(&path, keep)) {
            log.log(format!(
                "Keeping {} because it is protected by keep_paths.",
                path.display()
            ));
            continue;
        }
        remove_path_with_keep(&path, &keep_paths, &record.app_id, log)?;
    }

    remove_external_source_prefix(ctx, record, &app_dir, log)?;

    if !matches!(
        ctx.method.kind,
        MethodKind::PackageManager | MethodKind::Container | MethodKind::Universal
    ) && app_dir.exists()
    {
        remove_path_with_keep(&app_dir, &keep_paths, &record.app_id, log)?;
    }
    let _ = fs::remove_file(probe::pid_path(ctx.app_data, &ctx.recipe.id));
    let _ = fs::remove_file(probe::bom_path(ctx.app_data, &ctx.recipe.id));
    log.log("Removed installed files.");
    Ok(())
}

fn remove_path(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    if path == Path::new("/") {
        return Err("Refusing to remove the filesystem root.".to_string());
    }
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        if path == home {
            return Err(format!(
                "Refusing to remove the home directory {}.",
                path.display()
            ));
        }
    }
    if path.is_dir() {
        fs::remove_dir_all(path)
            .map_err(|err| format!("Failed to remove {}: {err}", path.display()))
    } else {
        fs::remove_file(path).map_err(|err| format!("Failed to remove {}: {err}", path.display()))
    }
}

fn remove_path_with_keep(
    path: &Path,
    keep_paths: &[PathBuf],
    app_id: &str,
    log: &mut JobLogger,
) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    if keep_paths.iter().any(|keep| keep == path) {
        log.log(format!(
            "Keeping {} because it is protected by keep_paths.",
            path.display()
        ));
        return Ok(());
    }
    let preserved = preserve_keep_paths(path, keep_paths, app_id)?;
    let result = remove_path(path);
    restore_keep_paths(path, preserved)?;
    result
}

fn preserve_keep_paths(
    root: &Path,
    keep_paths: &[PathBuf],
    app_id: &str,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let Some(parent) = root.parent() else {
        return Ok(Vec::new());
    };
    let mut preserved = Vec::new();
    for (index, keep) in keep_paths
        .iter()
        .filter(|keep| path_is_within(keep, root) && *keep != root)
        .enumerate()
    {
        if !keep.exists() {
            continue;
        }
        let relative = keep
            .strip_prefix(root)
            .map_err(|_| format!("Failed to preserve {}", keep.display()))?
            .to_path_buf();
        let backup = parent.join(format!(".{app_id}-keep-{index}"));
        let _ = remove_path(&backup);
        fs::rename(keep, &backup).map_err(|err| {
            format!(
                "Failed to preserve {} before removing {}: {err}",
                keep.display(),
                root.display()
            )
        })?;
        preserved.push((backup, relative));
    }
    Ok(preserved)
}

fn restore_keep_paths(root: &Path, preserved: Vec<(PathBuf, PathBuf)>) -> Result<(), String> {
    for (backup, relative) in preserved {
        let target = root.join(&relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("Failed to restore {}: {err}", target.display()))?;
        }
        if target.exists() {
            remove_path(&target)?;
        }
        fs::rename(&backup, &target).map_err(|err| {
            format!(
                "Failed to restore preserved path {}: {err}",
                target.display()
            )
        })?;
    }
    Ok(())
}

fn flatpak_apps(user_scope: bool, log: &mut JobLogger) -> Vec<String> {
    let mut command = vec![
        "flatpak".to_string(),
        "list".to_string(),
        "--app".to_string(),
        "--columns=application".to_string(),
    ];
    if user_scope {
        command.push("--user".to_string());
    }
    run_command(&command, None, &HashMap::new(), log)
        .map(|output| {
            output
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn snap_packages(log: &mut JobLogger) -> Vec<String> {
    run_command(
        &["snap".to_string(), "list".to_string()],
        None,
        &HashMap::new(),
        log,
    )
    .map(|output| {
        output
            .lines()
            .skip(1)
            .filter_map(|line| line.split_whitespace().next())
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

fn newly_installed(before: &[String], after: &[String]) -> Option<String> {
    after
        .iter()
        .find(|name| !before.iter().any(|old| old == *name))
        .cloned()
}

fn manager_program(manager: &str) -> &str {
    match manager {
        "apt" | "apt-get" => "apt-get",
        "rpm" | "dnf" => "dnf",
        other => other,
    }
}

/// Returns whether a package manager reports the package as installed. When
/// the manager binary itself is missing, returns true so the actual uninstall
/// command reports the actionable missing-command error.
fn package_is_present(manager: &str, package: &str, _log: &mut JobLogger) -> Result<bool, String> {
    if probe::find_in_path(manager_program(manager)).is_none() {
        return Ok(true);
    }
    Ok(manager_version(manager, package).is_some())
}

fn query_present(program: &str, args: &[String], contains: Option<&str>) -> Result<bool, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|err| command_error(program, &err))?;
    if !output.status.success() {
        return Ok(false);
    }
    if let Some(needle) = contains {
        return Ok(String::from_utf8_lossy(&output.stdout).contains(needle));
    }
    Ok(true)
}

/// Reason an uninstall must be performed manually instead of by EasyAI.
pub fn manual_uninstall_reason(method: &Method) -> Option<String> {
    let universal = method.universal.as_ref()?;
    if method
        .uninstall
        .as_ref()
        .and_then(|uninstall| uninstall.command.as_ref())
        .is_some()
    {
        return None;
    }
    match universal.format.as_str() {
        "flatpak" | "snap" | "deb" | "rpm" | "nix" | "appimage" => None,
        other => Some(format!(
            "Uninstalling '{other}' packages is manual. Remove it with the operating system's uninstaller or the application's own uninstaller."
        )),
    }
}

fn uninstall_container(
    ctx: &MethodContext<'_>,
    keep_paths: &[String],
    log: &mut JobLogger,
) -> Result<(), String> {
    let runtime = container_runtime(ctx.method)?;
    if ctx.method.compose.is_some() {
        let app_dir = probe::app_dir(ctx.app_data, ctx.install_root, &ctx.recipe.id);
        let file = compose_file_for_app_dir(ctx.method, &app_dir)?;
        if file.is_file() {
            let mut command = compose_base_command(&runtime, ctx.method, &ctx.recipe.id, &file);
            command.extend(
                ["down", "--remove-orphans", "--rmi", "local"]
                    .iter()
                    .map(|item| (*item).to_string()),
            );
            if let Err(err) = run_command(&command, None, &HashMap::new(), log) {
                log.log(format!(
                    "Compose down with local image cleanup failed, retrying without image removal: {err}"
                ));
                let mut retry = compose_base_command(&runtime, ctx.method, &ctx.recipe.id, &file);
                retry.push("down".to_string());
                retry.push("--remove-orphans".to_string());
                run_command(&retry, None, &HashMap::new(), log)?;
            }
        } else {
            log.log("Compose file was already absent; skipping compose down.");
        }
        log.log("Compose project removed.");
        return Ok(());
    }
    let name = container_name(&ctx.recipe.id);
    if container_exists(&runtime, &name)? {
        run_command(
            &[runtime.clone(), "rm".to_string(), "-f".to_string(), name],
            None,
            &HashMap::new(),
            log,
        )?;
        log.log("Container removed.");
    } else {
        log.log("Container was already absent.");
    }
    if let Some(image) = &ctx.method.image {
        let image_ref = container_image(image)?;
        match run_command(
            &[
                runtime.clone(),
                "image".to_string(),
                "rm".to_string(),
                image_ref,
            ],
            None,
            &HashMap::new(),
            log,
        ) {
            Ok(_) => log.log("Container image removed."),
            Err(err) => log.log(format!("Container image was left in place: {err}")),
        }
        for volume in &image.volumes {
            let Some(volume_name) = named_volume(volume) else {
                continue;
            };
            if volume_is_protected(volume, &volume_name, keep_paths) {
                log.log(format!(
                    "Keeping volume {volume_name} because of keep_paths."
                ));
                continue;
            }
            match run_command(
                &[
                    runtime.clone(),
                    "volume".to_string(),
                    "rm".to_string(),
                    volume_name.clone(),
                ],
                None,
                &HashMap::new(),
                log,
            ) {
                Ok(_) => log.log(format!("Removed volume {volume_name}.")),
                Err(err) => log.log(format!("Volume {volume_name} was left in place: {err}")),
            }
        }
    }
    Ok(())
}

fn container_exists(runtime: &str, name: &str) -> Result<bool, String> {
    let output = Command::new(runtime)
        .args(["inspect", name])
        .output()
        .map_err(|err| command_error(runtime, &err))?;
    if output.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    if stderr.contains("no such") || stderr.contains("not found") {
        Ok(false)
    } else {
        Err(format!(
            "Could not determine whether container {name} exists: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn volume_is_protected(spec: &str, volume_name: &str, keep_paths: &[String]) -> bool {
    let container_path = spec.split_once(':').map(|(_, target)| target);
    keep_paths.iter().any(|keep| {
        keep == volume_name
            || keep.starts_with(&format!("{volume_name}:"))
            || container_path
                .is_some_and(|target| keep == target || keep.starts_with(&format!("{target}/")))
    })
}

fn named_volume(spec: &str) -> Option<String> {
    let source = spec
        .split_once(':')
        .map(|(source, _)| source)
        .unwrap_or(spec);
    if source.is_empty()
        || source.starts_with('/')
        || source.starts_with('.')
        || source.starts_with('~')
    {
        return None;
    }
    Some(source.to_string())
}

fn uninstall_universal(
    ctx: &MethodContext<'_>,
    identity: &StoredIdentity,
    log: &mut JobLogger,
) -> Result<(), String> {
    let universal = ctx
        .method
        .universal
        .as_ref()
        .ok_or_else(|| "Universal method has no universal section.".to_string())?;
    let fallback = (!is_url(&universal.reference) && !universal.reference.contains("{version}"))
        .then(|| universal.reference.clone());
    match universal.format.as_str() {
        "flatpak" => {
            let app_id = identity.app_id.clone().or(fallback).ok_or_else(|| {
                "Flatpak app id was not recorded; reinstall the app before uninstalling."
                    .to_string()
            })?;
            if !query_present("flatpak", &["info".to_string(), app_id.clone()], None)? {
                log.log(format!(
                    "Flatpak app '{app_id}' is already absent; skipping uninstall."
                ));
            } else {
                let mut command = vec!["flatpak".to_string(), "uninstall".to_string()];
                if universal.scope == Some(UniversalScope::User) {
                    command.push("--user".to_string());
                }
                command.push("-y".to_string());
                command.push(app_id);
                run_command(&command, None, &HashMap::new(), log)?;
            }
        }
        "snap" => {
            let name = identity.app_id.clone().or(fallback).ok_or_else(|| {
                "Snap name was not recorded; reinstall the app before uninstalling.".to_string()
            })?;
            if !query_present("snap", &["list".to_string(), name.clone()], None)? {
                log.log(format!(
                    "Snap '{name}' is already absent; skipping uninstall."
                ));
            } else {
                run_command(
                    &elevate(
                        vec!["snap".to_string(), "remove".to_string(), name],
                        ctx.method.elevation,
                    ),
                    None,
                    &HashMap::new(),
                    log,
                )?;
            }
        }
        "deb" | "rpm" => {
            let package = identity.package.clone().ok_or_else(|| {
                "Package name was not recorded; reinstall the app before uninstalling.".to_string()
            })?;
            let manager = identity
                .manager
                .as_deref()
                .unwrap_or(if universal.format == "deb" {
                    "apt-get"
                } else {
                    "dnf"
                });
            if package_is_present(manager, &package, log)? {
                let command = manager_uninstall(manager, &package, ctx.method.elevation);
                run_command(&command, None, &HashMap::new(), log)?;
            } else {
                log.log(format!(
                    "Package '{package}' is already absent; skipping uninstall."
                ));
            }
        }
        "nix" => {
            let target = identity.app_id.clone().or(fallback).ok_or_else(|| {
                "Nix profile element was not recorded; reinstall the app before uninstalling."
                    .to_string()
            })?;
            if !query_present(
                "nix",
                &["profile".to_string(), "list".to_string()],
                Some(&target),
            )? {
                log.log(format!(
                    "Nix profile element '{target}' is already absent; skipping uninstall."
                ));
            } else {
                run_command(
                    &[
                        "nix".to_string(),
                        "profile".to_string(),
                        "remove".to_string(),
                        target,
                    ],
                    None,
                    &HashMap::new(),
                    log,
                )?;
            }
        }
        "appimage" => {}
        other => {
            if ctx
                .method
                .uninstall
                .as_ref()
                .and_then(|uninstall| uninstall.command.as_ref())
                .is_some()
            {
                log.log(format!(
                    "No automatic removal exists for '{other}' packages; the declared uninstall command was used."
                ));
            } else {
                return Err(manual_uninstall_reason(ctx.method).unwrap_or_else(|| {
                    format!(
                        "Uninstalling '{other}' packages is manual. Remove it with the operating system's uninstaller or the application's own uninstaller."
                    )
                }));
            }
        }
    }
    Ok(())
}

fn remove_external_source_prefix(
    ctx: &MethodContext<'_>,
    record: &InstalledApp,
    app_dir: &Path,
    log: &mut JobLogger,
) -> Result<(), String> {
    let Some(prefix) = ctx
        .method
        .source
        .as_ref()
        .and_then(|source| source.build.as_ref())
        .and_then(|build| build.prefix.as_deref())
    else {
        return Ok(());
    };
    let mut prefix = expand_path(prefix, record, app_dir);
    if prefix.is_relative() {
        prefix = app_dir.join(prefix);
    }
    if prefix == app_dir || path_is_within(app_dir, &prefix) {
        return Ok(());
    }
    if !prefix.exists() {
        return Ok(());
    }
    let apps_root = probe::apps_dir(ctx.app_data, ctx.install_root);
    if prefix == apps_root {
        log.log(format!(
            "Refusing to remove the shared apps directory {}.",
            prefix.display()
        ));
        return Ok(());
    }
    if path_is_within(&prefix, &apps_root) {
        remove_path(&prefix)?;
        log.log(format!("Removed build prefix {}.", prefix.display()));
    } else {
        log.log(format!(
            "External build prefix {} was not removed automatically; add it to uninstall.remove_paths if it belongs to this app.",
            prefix.display()
        ));
    }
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
        if method.compose.is_some() {
            let app_dir = PathBuf::from(&record.install_dir);
            let Ok(file) = compose_file_for_app_dir(method, &app_dir) else {
                return false;
            };
            let mut command = Command::new(&runtime);
            command.args(compose_base_command(
                &runtime,
                method,
                &record.app_id,
                &file,
            ));
            command.args(["ps", "--status", "running", "-q"]);
            return command
                .output()
                .map(|output| {
                    output.status.success()
                        && !String::from_utf8_lossy(&output.stdout).trim().is_empty()
                })
                .unwrap_or(false);
        }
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
                output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "true"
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

fn install_release(ctx: &MethodContext<'_>, log: &mut JobLogger) -> Result<InstalledApp, String> {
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
    log.progress("Extracting", "Extracting archive…", None, None);
    extract(&archive, &staging)?;
    log.progress("Installing", "Activating new version…", None, None);
    if install_dir.exists() {
        fs::remove_dir_all(&install_dir)
            .map_err(|err| format!("Failed to replace existing install: {err}"))?;
    }
    fs::rename(&staging, &install_dir)
        .map_err(|err| format!("Failed to activate the new version: {err}"))?;
    let _ = fs::remove_file(&archive);

    let app = installed(
        ctx,
        version.clone(),
        install_dir.to_string_lossy().to_string(),
    );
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
    let (url, version) = if let Some(url) = &source.url {
        (url.clone(), "portable".to_string())
    } else {
        let repo = source
            .repo
            .as_ref()
            .ok_or_else(|| "Portable method has no repository.".to_string())?;
        let asset_template = probe::asset_for(source, ctx.platform)?;
        let release = fetch_latest_release(repo, &asset_template)?;
        let version = normalize_version(&release.tag)?;
        let asset_name = asset_template.replace("{version}", &version);
        let url = release
            .assets
            .iter()
            .find(|asset| asset.name == asset_name)
            .ok_or_else(|| format!("Release does not include '{asset_name}'."))?
            .url
            .clone();
        (url, version)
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

    let staging = app_dir.with_file_name(format!(".{}.staging", ctx.recipe.id));
    let backup = app_dir.with_file_name(format!(".{}.old", ctx.recipe.id));
    let _ = fs::remove_dir_all(&staging);
    let _ = fs::remove_dir_all(&backup);
    if let Some(parent) = app_dir.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create the apps directory: {err}"))?;
    }
    log.progress("Extracting", "Extracting archive…", None, None);
    extract(&archive, &staging)?;
    if app_dir.exists() {
        log.progress("Installing", "Activating bundle…", None, None);
        fs::rename(app_dir, &backup)
            .map_err(|err| format!("Failed to stage the existing bundle: {err}"))?;
    }
    if let Err(err) = fs::rename(&staging, app_dir) {
        if backup.exists() {
            let _ = fs::rename(&backup, app_dir);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("Failed to activate the portable bundle: {err}"));
    }
    let _ = fs::remove_dir_all(&backup);
    let _ = fs::remove_file(&archive);

    let app = installed(ctx, version, app_dir.to_string_lossy().to_string());
    log.log(format!("Installed {} portable bundle.", ctx.recipe.name));
    Ok(app)
}

fn install_container(
    ctx: &MethodContext<'_>,
    app_dir: &Path,
    log: &mut JobLogger,
) -> Result<InstalledApp, String> {
    let runtime = container_runtime(ctx.method)?;
    if let Some(compose) = &ctx.method.compose {
        let checkout = checkout_container_source(ctx, app_dir, log)?;
        let file = compose_file_for_checkout(ctx.method, &checkout)?;
        if !file.is_file() {
            return Err(format!(
                "Compose file '{}' was not found in the checked out repository.",
                compose.file
            ));
        }
        let mut command = compose_base_command(&runtime, ctx.method, &ctx.recipe.id, &file);
        command.push("up".to_string());
        command.push("-d".to_string());
        command.extend(compose.services.iter().cloned());
        run_command(&command, None, &HashMap::new(), log)?;
        let app = installed(
            ctx,
            "compose".to_string(),
            app_dir.to_string_lossy().to_string(),
        );
        wait_for_health(ctx, Some(&app), log, Duration::from_secs(30))?;
        log.log("Started Compose project.");
        return Ok(app);
    }

    let image = ctx
        .method
        .image
        .as_ref()
        .ok_or_else(|| "Container method has no image.".to_string())?;
    let image_ref = container_image(image)?;
    if let Some(build) = &ctx.method.container_build {
        let checkout = checkout_container_source(ctx, app_dir, log)?;
        let context_path = safe_child(&checkout, &build.context)?;
        let dockerfile = safe_child(&checkout, &build.dockerfile)?;
        if !dockerfile.is_file() {
            return Err(format!(
                "Dockerfile '{}' was not found in the checked out repository.",
                build.dockerfile
            ));
        }
        let mut command = vec![
            runtime.clone(),
            "build".to_string(),
            "-t".to_string(),
            image_ref.clone(),
            "-f".to_string(),
            dockerfile.to_string_lossy().to_string(),
        ];
        for (key, value) in &build.args {
            command.push("--build-arg".to_string());
            command.push(format!("{key}={value}"));
        }
        command.push(context_path.to_string_lossy().to_string());
        run_command(&command, None, &HashMap::new(), log)?;
    } else {
        run_command(
            &[runtime.clone(), "pull".to_string(), image_ref.clone()],
            None,
            &HashMap::new(),
            log,
        )?;
    }
    let name = container_name(&ctx.recipe.id);
    let _ = run_command(
        &[
            runtime.clone(),
            "rm".to_string(),
            "-f".to_string(),
            name.clone(),
        ],
        None,
        &HashMap::new(),
        log,
    );
    let command = container_run_command(ctx.method, &runtime, &name, &image_ref);
    run_command(&command, None, &HashMap::new(), log)?;
    // Record the resolved image digest rather than the mutable tag, so update
    // checks can tell whether a newer image was published under the same tag.
    let version =
        container_installed_version(&runtime, &image_ref).unwrap_or_else(|| image_ref.clone());
    let app = installed(ctx, version, name.clone());
    wait_for_health(ctx, Some(&app), log, Duration::from_secs(30))?;
    log.log(format!("Started container {name}."));
    Ok(app)
}

fn parse_inspect_digest(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some((_, digest)) = text.split_once('@') {
        if digest.starts_with("sha256:") {
            return Some(digest.to_string());
        }
    }
    text.starts_with("sha256:").then(|| text.to_string())
}

fn container_installed_version(runtime: &str, image_ref: &str) -> Option<String> {
    for format in ["{{index .RepoDigests 0}}", "{{.Id}}"] {
        let Ok(output) = Command::new(runtime)
            .args(["image", "inspect", "--format", format, image_ref])
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        if let Some(digest) = parse_inspect_digest(&text) {
            return Some(digest);
        }
    }
    None
}

fn checkout_container_source(
    ctx: &MethodContext<'_>,
    app_dir: &Path,
    log: &mut JobLogger,
) -> Result<PathBuf, String> {
    let source = ctx
        .method
        .source
        .as_ref()
        .ok_or_else(|| "Container source is missing.".to_string())?;
    let git = source
        .git
        .as_deref()
        .ok_or_else(|| "Container source has no git URL.".to_string())?;
    let git_ref = source
        .git_ref
        .as_deref()
        .ok_or_else(|| "Container source has no pinned ref.".to_string())?;
    fs::create_dir_all(app_dir)
        .map_err(|err| format!("Failed to create the app directory: {err}"))?;
    let checkout = app_dir.join("src");
    if checkout.exists() {
        fs::remove_dir_all(&checkout)
            .map_err(|err| format!("Failed to clear the previous checkout: {err}"))?;
    }
    git_clone_with_fallback(git, git_ref, &checkout, &mut |args| {
        run_command(args, None, &HashMap::new(), log)
    })?;
    Ok(checkout)
}

fn safe_child(base: &Path, relative: &str) -> Result<PathBuf, String> {
    let relative = Path::new(relative.trim());
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(format!(
            "Refusing unsafe repository path '{}'.",
            relative.display()
        ));
    }
    Ok(base.join(relative))
}

fn compose_file_for_checkout(method: &Method, checkout: &Path) -> Result<PathBuf, String> {
    let compose = method
        .compose
        .as_ref()
        .ok_or_else(|| "Container method has no compose section.".to_string())?;
    safe_child(checkout, &compose.file)
}

fn compose_file_for_app_dir(method: &Method, app_dir: &Path) -> Result<PathBuf, String> {
    compose_file_for_checkout(method, &app_dir.join("src"))
}

fn compose_project(method: &Method, app_id: &str) -> String {
    method
        .compose
        .as_ref()
        .and_then(|compose| compose.project.clone())
        .filter(|project| !project.trim().is_empty())
        .unwrap_or_else(|| container_name(app_id))
}

fn compose_base_command(runtime: &str, method: &Method, app_id: &str, file: &Path) -> Vec<String> {
    vec![
        runtime.to_string(),
        "compose".to_string(),
        "-p".to_string(),
        compose_project(method, app_id),
        "-f".to_string(),
        file.to_string_lossy().to_string(),
    ]
}

fn install_package(ctx: &MethodContext<'_>, log: &mut JobLogger) -> Result<InstalledApp, String> {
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
    let version = manager_version(&package.manager, &package.package).unwrap_or_else(|| {
        package
            .version
            .clone()
            .unwrap_or_else(|| "unknown".to_string())
    });
    log.log(format!(
        "Installed {} through {}.",
        package.package, package.manager
    ));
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
                    env_dir
                        .join("bin")
                        .join("python")
                        .to_string_lossy()
                        .to_string(),
                ]
            } else {
                vec![
                    env_dir
                        .join("bin")
                        .join("pip")
                        .to_string_lossy()
                        .to_string(),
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
            let version = language
                .version
                .clone()
                .unwrap_or_else(|| "latest".to_string());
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
    Ok(installed(
        ctx,
        version,
        app_dir.to_string_lossy().to_string(),
    ))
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
    let path = downloads.join(format!("{}-install.script", ctx.recipe.id));
    ensure_archive(&script.url, &path, script.sha256.as_deref(), log)?;
    let shell = script.shell.as_deref().unwrap_or("sh");
    let command = elevate(script_command(shell, &path)?, ctx.method.elevation);
    run_command(&command, Some(app_dir), &service_env(ctx.method), log)?;
    let version = if let Some(probe) = &script.probe {
        run_command(probe, Some(app_dir), &HashMap::new(), log)
            .ok()
            .and_then(|output| output.lines().next().map(|line| line.trim().to_string()))
            .unwrap_or_else(|| "unknown".to_string())
    } else {
        "unknown".to_string()
    };
    log.log(format!("Install script finished ({version})."));
    Ok(installed(
        ctx,
        version,
        app_dir.to_string_lossy().to_string(),
    ))
}

fn split_launch_command(command: &str) -> Vec<String> {
    command.split_whitespace().map(str::to_string).collect()
}

fn locate_appimage(ctx: &MethodContext<'_>, app_dir: &Path) -> Result<PathBuf, String> {
    let installed = app_dir.join(APPIMAGE_FILE);
    if installed.is_file() {
        return Ok(installed);
    }
    if let Some(found) = appimage_from_integrated_desktop(ctx) {
        return Ok(found);
    }
    Ok(installed)
}

/// AppImageLauncher moves new AppImages into `~/Applications` and leaves an
/// `appimagekit_*.desktop` entry pointing at the moved file. That entry is the
/// authoritative record of where the AppImage went, so follow its `Exec=`
/// when the original file is gone.
fn appimage_from_integrated_desktop(ctx: &MethodContext<'_>) -> Option<PathBuf> {
    integrated_appimage_for(&integration_entries_dir()?, ctx)
}

fn integrated_appimage_for(entries_dir: &Path, ctx: &MethodContext<'_>) -> Option<PathBuf> {
    let hints = appimage_search_hints(ctx);
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in fs::read_dir(entries_dir)
        .ok()?
        .filter_map(|entry| entry.ok())
    {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with("appimagekit_") || !name.ends_with(".desktop") {
            continue;
        }
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(_) => continue,
        };
        let metadata = content.to_ascii_lowercase();
        if !hints.iter().any(|hint| metadata.contains(hint)) {
            continue;
        }
        let Some(target) = integrated_appimage_target(&content) else {
            continue;
        };
        if !target.is_file() {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        candidates.push((modified, target));
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));
    candidates.into_iter().next().map(|(_, path)| path)
}

fn appimage_search_hints(ctx: &MethodContext<'_>) -> Vec<String> {
    let mut hints = vec![
        ctx.recipe.id.to_ascii_lowercase(),
        ctx.recipe.name.to_ascii_lowercase(),
    ];
    if let Some(source) = ctx.method.source.as_ref() {
        if let Some(repo) = source.repo.as_deref() {
            hints.push(repo.to_ascii_lowercase());
            if let Some((_, repo_name)) = repo.split_once('/') {
                hints.push(repo_name.to_ascii_lowercase());
            }
        }
    }
    hints.retain(|hint| !hint.is_empty());
    hints
}

fn integrated_appimage_target(content: &str) -> Option<PathBuf> {
    let mut in_main_section = true;
    let mut exec = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_main_section = trimmed == "[Desktop Entry]";
            continue;
        }
        if !in_main_section || exec.is_some() {
            continue;
        }
        if let Some(value) = trimmed.strip_prefix("Exec=") {
            exec = Some(value.trim());
        }
    }
    let exec = exec?;
    let program = exec
        .strip_prefix('"')
        .and_then(|rest| rest.split('"').next())
        .or_else(|| exec.split_whitespace().next())?;
    let path = PathBuf::from(program);
    if path.is_absolute() && path.is_file() {
        Some(path)
    } else {
        None
    }
}

fn integration_entries_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let dir = home.join(".local/share/applications");
    dir.is_dir().then_some(dir)
}

fn script_command(shell: &str, path: &Path) -> Result<Vec<String>, String> {
    let path = path.to_string_lossy().to_string();
    match shell {
        "sh" | "bash" => Ok(vec![shell.to_string(), path]),
        "pwsh" | "powershell" => Ok(vec![
            shell.to_string(),
            "-NoProfile".to_string(),
            "-File".to_string(),
            path,
        ]),
        "cmd" => Ok(vec!["cmd".to_string(), "/C".to_string(), path]),
        other => Err(format!(
            "Unsupported script shell '{other}'. Use sh, bash, pwsh, or cmd."
        )),
    }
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
    for dep in &build.deps {
        if probe::find_in_path(dep).is_none() {
            return Err(format!(
                "Build dependency '{dep}' is not installed or not on PATH."
            ));
        }
    }
    if app_dir.exists() {
        fs::remove_dir_all(app_dir)
            .map_err(|err| format!("Failed to clear the source directory: {err}"))?;
    }
    fs::create_dir_all(app_dir)
        .map_err(|err| format!("Failed to create the source directory: {err}"))?;
    let checkout = app_dir.join("src");
    git_clone_with_fallback(git, reference, &checkout, &mut |args| {
        run_command(args, None, &HashMap::new(), log)
    })?;
    let prefix = build.prefix.as_deref().map(|prefix| {
        prefix
            .replace("{app_dir}", &app_dir.to_string_lossy())
            .replace("{source_dir}", &checkout.to_string_lossy())
    });
    let mut build_env = HashMap::new();
    if let Some(prefix) = &prefix {
        build_env.insert("PREFIX".to_string(), prefix.clone());
    }
    for command in &build.commands {
        let command = expand_paths_in_command(command, app_dir, &checkout, prefix.as_deref());
        run_command(&command, Some(&checkout), &build_env, log)?;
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
                let command = cargo_install_git_command(app_dir, git, reference, &language.package);
                run_command(&command, None, &HashMap::new(), log)?;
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
            "go" => {
                let mut env = HashMap::new();
                env.insert(
                    "GOBIN".to_string(),
                    app_dir.join("bin").to_string_lossy().to_string(),
                );
                run_command(
                    &[
                        "go".to_string(),
                        "install".to_string(),
                        format!("{}@{}", language.package, reference),
                    ],
                    None,
                    &env,
                    log,
                )?;
            }
            other => return Err(format!("Unsupported VCS ecosystem '{other}'.")),
        }
    } else if let Some(package) = &ctx.method.package {
        match package.manager.as_str() {
            "cargo" => {
                let command = vec![
                    "cargo".to_string(),
                    "install".to_string(),
                    "--root".to_string(),
                    app_dir.to_string_lossy().to_string(),
                    "--git".to_string(),
                    git.clone(),
                    if git_ref_is_commit(reference) {
                        "--rev".to_string()
                    } else {
                        "--tag".to_string()
                    },
                    reference.clone(),
                    package.package.clone(),
                ];
                run_command(&command, None, &HashMap::new(), log)?;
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
            "pip" | "python" | "uv" => {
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
                        format!("{} @ git+{}@{}", package.package, git, reference),
                    ],
                    None,
                    &HashMap::new(),
                    log,
                )?;
            }
            other => {
                return Err(format!(
                    "VCS package installs do not support the '{other}' manager."
                ));
            }
        }
    }
    log.log(format!("Installed from git ref {reference}."));
    Ok(installed(
        ctx,
        reference.clone(),
        app_dir.to_string_lossy().to_string(),
    ))
}

fn git_clone_commands(
    git: &str,
    reference: &str,
    checkout: &Path,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let checkout = checkout.to_string_lossy().to_string();
    let shallow = vec![
        "git".to_string(),
        "clone".to_string(),
        "--depth".to_string(),
        "1".to_string(),
        "--branch".to_string(),
        reference.to_string(),
        git.to_string(),
        checkout.clone(),
    ];
    let full = vec![
        "git".to_string(),
        "clone".to_string(),
        git.to_string(),
        checkout.clone(),
    ];
    let checkout_ref = vec![
        "git".to_string(),
        "-C".to_string(),
        checkout,
        "checkout".to_string(),
        reference.to_string(),
    ];
    (shallow, full, checkout_ref)
}

/// Clones a repository at `reference`. A shallow clone fails for commit SHAs
/// and for servers that reject `--branch`; in that case the partial checkout
/// is removed and a full clone plus explicit checkout is used.
fn git_clone_with_fallback(
    git: &str,
    reference: &str,
    checkout: &Path,
    run: &mut dyn FnMut(&[String]) -> Result<String, String>,
) -> Result<(), String> {
    let (shallow, full, checkout_ref) = git_clone_commands(git, reference, checkout);
    if run(&shallow).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_dir_all(checkout);
    run(&full)?;
    run(&checkout_ref)?;
    Ok(())
}

fn cargo_install_git_command(
    app_dir: &Path,
    git: &str,
    reference: &str,
    package: &str,
) -> Vec<String> {
    vec![
        "cargo".to_string(),
        "install".to_string(),
        "--root".to_string(),
        app_dir.to_string_lossy().to_string(),
        "--git".to_string(),
        git.to_string(),
        if git_ref_is_commit(reference) {
            "--rev".to_string()
        } else {
            "--tag".to_string()
        },
        reference.to_string(),
        package.to_string(),
    ]
}

fn git_ref_is_commit(reference: &str) -> bool {
    (7..=40).contains(&reference.len()) && reference.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn set_uninstall_identity(app: &mut InstalledApp, identity: &StoredIdentity) -> Result<(), String> {
    if identity.is_empty() {
        return Ok(());
    }
    let mut provenance: serde_json::Value = app
        .provenance_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    provenance["uninstall"] = serde_json::to_value(identity)
        .map_err(|err| format!("Failed to record uninstall identity: {err}"))?;
    app.provenance_json = Some(provenance.to_string());
    Ok(())
}

fn stored_identity(record: &InstalledApp) -> StoredIdentity {
    record
        .provenance_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|value| value.get("uninstall").cloned())
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

fn universal_bundle_identity(universal: &crate::catalog::UniversalSpec) -> Option<String> {
    let name = universal.asset.as_deref().unwrap_or(&universal.reference);
    match universal.format.as_str() {
        "snap" => crate::catalog::snap_name_from_asset(name),
        "flatpak" => crate::catalog::flatpak_app_id_from_asset(name),
        "nix" => Some(universal.reference.clone()),
        _ => None,
    }
}

fn package_name_from_bundle(format: &str, path: &Path, log: &mut JobLogger) -> Option<String> {
    let command = match format {
        "deb" => vec![
            "dpkg-deb".to_string(),
            "-f".to_string(),
            path.to_string_lossy().to_string(),
            "Package".to_string(),
        ],
        "rpm" => vec![
            "rpm".to_string(),
            "-qp".to_string(),
            "--qf".to_string(),
            "%{NAME}".to_string(),
            path.to_string_lossy().to_string(),
        ],
        _ => return None,
    };
    run_command(&command, None, &HashMap::new(), log)
        .ok()
        .map(|output| output.trim().to_string())
        .filter(|name| !name.is_empty())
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
    log.progress("Resolving", "Resolving download source…", None, None);
    let resolved = universal_source(universal)?;
    let source = resolved.source;
    let mut identity = StoredIdentity {
        format: Some(universal.format.clone()),
        app_id: universal_bundle_identity(universal),
        ..Default::default()
    };
    fs::create_dir_all(app_dir)
        .map_err(|err| format!("Failed to create the app directory: {err}"))?;
    match universal.format.as_str() {
        "appimage" => {
            log.progress("Installing", "Preparing AppImage…", None, None);
            let path = app_dir.join(APPIMAGE_FILE);
            ensure_archive(&source, &path, None, log)?;
            log.progress("Installing", "Making AppImage executable…", None, None);
            platform::make_executable(&path)?;
            log.progress("Installing", "AppImage ready", None, None);
        }
        "flatpak" => {
            let user_scope = match universal.scope {
                Some(UniversalScope::User) => true,
                Some(UniversalScope::System) => false,
                // Keep the historical behavior for recipes that predate `scope`.
                None => is_url(&source),
            };
            let before = flatpak_apps(user_scope, log);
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
            if identity.app_id.is_none() {
                identity.app_id = newly_installed(&before, &flatpak_apps(user_scope, log));
            }
        }
        "snap" => {
            let before = snap_packages(log);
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
            if identity.app_id.is_none() {
                identity.app_id = newly_installed(&before, &snap_packages(log));
            }
        }
        "deb" => {
            let bundle = download_universal(ctx, universal, &source, "deb", log)?;
            identity.package = package_name_from_bundle("deb", &bundle, log);
            identity.manager = Some("apt-get".to_string());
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
            identity.package = package_name_from_bundle("rpm", &bundle, log);
            identity.manager = Some("dnf".to_string());
            let command =
                manager_install("dnf", &bundle.to_string_lossy(), None, ctx.method.elevation);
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
            identity.app_id = Some(source.clone());
        }
        other => return Err(format!("Unsupported universal format '{other}'.")),
    }
    log.log(format!(
        "Installed {} via {}.",
        ctx.recipe.name, universal.format
    ));
    let version = resolved.version.unwrap_or_else(|| source.clone());
    let mut app = installed(ctx, version, app_dir.to_string_lossy().to_string());
    set_uninstall_identity(&mut app, &identity)?;
    Ok(app)
}

fn universal_source(
    universal: &crate::catalog::UniversalSpec,
) -> Result<ResolvedUniversal, String> {
    if let (Some(repo), Some(asset)) = (&universal.repo, &universal.asset) {
        let release = fetch_latest_release(repo, asset)?;
        let version = normalize_version(&release.tag)?;
        let name = asset.replace("{version}", &version);
        let source = release
            .assets
            .iter()
            .find(|candidate| candidate.name == name)
            .map(|candidate| candidate.url.clone())
            .ok_or_else(|| format!("Release {version} does not include '{name}'."))?;
        return Ok(ResolvedUniversal {
            source,
            version: Some(version),
        });
    }
    Ok(ResolvedUniversal {
        source: universal.reference.clone(),
        version: None,
    })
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
    if platform::needs_sudo_prefix(elevation) {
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
        "containerBuild": ctx.method.container_build,
        "compose": ctx.method.compose,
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

fn verify_binary(
    ctx: &MethodContext<'_>,
    app: &InstalledApp,
    log: &mut JobLogger,
) -> Result<(), String> {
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
    match run_command(
        &[command[0].clone(), "--version".to_string()],
        None,
        &HashMap::new(),
        log,
    ) {
        Ok(output) => log.log(format!("Version check: {}", output.trim())),
        Err(err) => log.log(format!(
            "Version check skipped; the command did not accept --version: {err}"
        )),
    }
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

fn expand_paths_in_command(
    command: &[String],
    app_dir: &Path,
    checkout: &Path,
    prefix: Option<&str>,
) -> Vec<String> {
    let default_prefix = app_dir.to_string_lossy().to_string();
    let prefix = prefix.unwrap_or(&default_prefix);
    command
        .iter()
        .map(|part| {
            part.replace("{app_dir}", &app_dir.to_string_lossy())
                .replace("{source_dir}", &checkout.to_string_lossy())
                .replace("{prefix}", prefix)
        })
        .collect()
}

fn expand_path(path: &str, record: &InstalledApp, app_dir: &Path) -> PathBuf {
    let expanded = path
        .replace("{install_dir}", &record.install_dir)
        .replace("{app_dir}", &app_dir.to_string_lossy());
    PathBuf::from(expand_env_vars(&expand_tilde(&expanded)))
}

fn expand_tilde(path: &str) -> String {
    let Some(home) = std::env::var_os("HOME") else {
        return path.to_string();
    };
    let home = home.to_string_lossy();
    if path == "~" {
        home.to_string()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else {
        path.to_string()
    }
}

fn expand_env_vars(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut output = String::with_capacity(input.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '$' {
            output.push(chars[index]);
            index += 1;
            continue;
        }
        if index + 1 < chars.len() && chars[index + 1] == '{' {
            if let Some(end) = chars[index + 2..].iter().position(|ch| *ch == '}') {
                let name: String = chars[index + 2..index + 2 + end].iter().collect();
                if let Ok(value) = std::env::var(&name) {
                    output.push_str(&value);
                    index += end + 3;
                    continue;
                }
            }
        } else {
            let start = index + 1;
            let mut end = start;
            while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
                end += 1;
            }
            if end > start {
                let name: String = chars[start..end].iter().collect();
                if let Ok(value) = std::env::var(&name) {
                    output.push_str(&value);
                    index = end;
                    continue;
                }
            }
        }
        output.push('$');
        index += 1;
    }
    output
}

fn path_is_within(path: &Path, parent: &Path) -> bool {
    path == parent || path.starts_with(parent)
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
            (HealthCheck::Port { port }, _) => TcpStream::connect(("127.0.0.1", *port)).is_ok(),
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
    platform::process_alive(pid)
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

/// Commands that will run with elevation for this install method, rendered
/// for display in the install plan. Empty when the method does not request
/// elevation.
pub fn planned_elevation_commands(method: &Method) -> Vec<String> {
    if !method.elevation {
        return Vec::new();
    }
    let mut commands: Vec<Vec<String>> = Vec::new();
    match method.kind {
        MethodKind::PackageManager => {
            if let Some(package) = &method.package {
                commands.push(manager_install(
                    &package.manager,
                    &package.package,
                    package.version.as_deref(),
                    method.elevation,
                ));
            }
        }
        MethodKind::Universal => {
            if let Some(universal) = &method.universal {
                match universal.format.as_str() {
                    "snap" => commands.push(elevate(
                        vec![
                            "snap".to_string(),
                            "install".to_string(),
                            universal.reference.clone(),
                        ],
                        method.elevation,
                    )),
                    "deb" => commands.push(manager_install(
                        "apt-get",
                        "<downloaded .deb package>",
                        None,
                        method.elevation,
                    )),
                    "rpm" => commands.push(manager_install(
                        "dnf",
                        "<downloaded .rpm package>",
                        None,
                        method.elevation,
                    )),
                    _ => {}
                }
            }
        }
        MethodKind::Script => {
            if let Some(script) = &method.script {
                let shell = script.shell.as_deref().unwrap_or("sh");
                if let Ok(command) = script_command(shell, Path::new("<downloaded install script>"))
                {
                    commands.push(elevate(command, method.elevation));
                }
            }
        }
        _ => {}
    }
    commands
        .into_iter()
        .map(|command| command.join(" "))
        .collect()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerDiagnostics {
    pub runtime: String,
    pub container: String,
    pub status: String,
    pub running: bool,
    pub logs: String,
    pub diagnosis: String,
}

fn capture_command(program: &str, args: &[String]) -> Result<(bool, String, String), String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| command_error(program, &err))?;
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    ))
}

/// Collects container status and the most recent logs so the detail page can
/// explain start failures without requiring the user to run docker/podman by
/// hand.
pub fn container_diagnostics(
    app_data: &Path,
    install_root: Option<&Path>,
    recipe_id: &str,
    method: &Method,
) -> Result<ContainerDiagnostics, String> {
    if method.kind != MethodKind::Container {
        return Err("This application does not use a container install method.".to_string());
    }
    let runtime = container_runtime(method)?;
    let (container, status, logs) = if method.compose.is_some() {
        let app_dir = probe::app_dir(app_data, install_root, recipe_id);
        let file = compose_file_for_app_dir(method, &app_dir)?;
        let base = compose_base_command(&runtime, method, recipe_id, &file);
        let container = compose_project(method, recipe_id);
        let (ps_ok, ps_out, ps_err) = capture_command(
            &runtime,
            &base[1..]
                .iter()
                .cloned()
                .chain(["ps".to_string()])
                .collect::<Vec<_>>(),
        )?;
        let status = if ps_ok && !ps_out.is_empty() {
            ps_out
        } else if !ps_ok {
            format!("unavailable ({ps_err})")
        } else {
            "not running".to_string()
        };
        let logs = capture_command(
            &runtime,
            &base[1..]
                .iter()
                .cloned()
                .chain(["logs".to_string(), "--tail".to_string(), "200".to_string()])
                .collect::<Vec<_>>(),
        )
        .map(|(_, out, err)| if out.is_empty() { err } else { out })
        .unwrap_or_default();
        (container, status, logs)
    } else {
        let name = container_name(recipe_id);
        let (inspect_ok, status, inspect_err) = capture_command(
            &runtime,
            &[
                "inspect".to_string(),
                "-f".to_string(),
                "{{.State.Status}}".to_string(),
                name.clone(),
            ],
        )?;
        let status = if inspect_ok {
            status
        } else {
            format!("not found ({inspect_err})")
        };
        let (_, out, err) = capture_command(
            &runtime,
            &[
                "logs".to_string(),
                "--tail".to_string(),
                "200".to_string(),
                name.clone(),
            ],
        )?;
        let logs = if out.is_empty() { err } else { out };
        (name, status, logs)
    };
    let running = status.eq_ignore_ascii_case("running");
    let diagnosis = if status.starts_with("not found") || status.starts_with("unavailable") {
        format!(
            "Container '{container}' is not available through {runtime}. Check the install job log for pull/run failures."
        )
    } else if !running {
        format!(
            "Container '{container}' is not running (status: {status}). Check the logs below and the latest start job log."
        )
    } else if logs.trim().is_empty() {
        format!("Container '{container}' is running but has not produced logs yet.")
    } else {
        format!("Container '{container}' is running. Showing the last 200 log lines.")
    };
    Ok(ContainerDiagnostics {
        runtime,
        container,
        status,
        running,
        logs,
        diagnosis,
    })
}

pub(crate) fn container_runtime(method: &Method) -> Result<String, String> {
    let requested = method
        .image
        .as_ref()
        .and_then(|image| image.runtime.as_deref())
        .or_else(|| {
            method
                .compose
                .as_ref()
                .and_then(|compose| compose.runtime.as_deref())
        })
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

pub(crate) fn container_name(app_id: &str) -> String {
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

fn container_run_command(method: &Method, runtime: &str, name: &str, image: &str) -> Vec<String> {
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
    match image_spec.gpu.as_deref() {
        Some("auto") | Some("cuda") => {
            if runtime == "podman" {
                command.push("--device".to_string());
                command.push("nvidia.com/gpu=all".to_string());
            } else {
                command.push("--gpus".to_string());
                command.push("all".to_string());
            }
        }
        Some("rocm") => {
            command.push("--device".to_string());
            command.push("/dev/kfd".to_string());
            command.push("--device".to_string());
            command.push("/dev/dri".to_string());
            if runtime != "podman" {
                command.push("--group-add".to_string());
                command.push("video".to_string());
            }
        }
        _ => {}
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
        "brew" => vec![
            "brew".to_string(),
            "install".to_string(),
            package.to_string(),
        ],
        "winget" => vec![
            "winget".to_string(),
            "install".to_string(),
            "--id".to_string(),
            package.to_string(),
            "--exact".to_string(),
            "--silent".to_string(),
        ],
        "scoop" => vec![
            "scoop".to_string(),
            "install".to_string(),
            package.to_string(),
        ],
        "apt" | "apt-get" => vec![
            "apt-get".to_string(),
            "install".to_string(),
            "-y".to_string(),
            package.to_string(),
        ],
        "dnf" | "rpm" => vec![
            "dnf".to_string(),
            "install".to_string(),
            "-y".to_string(),
            package.to_string(),
        ],
        "zypper" => vec![
            "zypper".to_string(),
            "--non-interactive".to_string(),
            "install".to_string(),
            package.to_string(),
        ],
        "apk" => vec!["apk".to_string(), "add".to_string(), package.to_string()],
        "pacman" => vec![
            "pacman".to_string(),
            "-S".to_string(),
            "--noconfirm".to_string(),
            package.to_string(),
        ],
        "choco" => vec![
            "choco".to_string(),
            "install".to_string(),
            package.to_string(),
            "-y".to_string(),
        ],
        _ => vec![
            manager.to_string(),
            "install".to_string(),
            package.to_string(),
        ],
    };
    if let Some(version) = version {
        if manager == "brew" && command.len() >= 3 {
            command[2] = format!("{package}@{version}");
        }
    }
    if platform::needs_sudo_prefix(elevation) {
        command.insert(0, "sudo".to_string());
        command.insert(1, "-n".to_string());
    }
    command
}

fn manager_uninstall(manager: &str, package: &str, elevation: bool) -> Vec<String> {
    let mut command = match manager {
        "brew" => vec![
            "brew".to_string(),
            "uninstall".to_string(),
            package.to_string(),
        ],
        "winget" => vec![
            "winget".to_string(),
            "uninstall".to_string(),
            "--id".to_string(),
            package.to_string(),
            "--exact".to_string(),
            "--silent".to_string(),
        ],
        "scoop" => vec![
            "scoop".to_string(),
            "uninstall".to_string(),
            package.to_string(),
        ],
        "apt" | "apt-get" => vec![
            "apt-get".to_string(),
            "remove".to_string(),
            "-y".to_string(),
            package.to_string(),
        ],
        "dnf" | "rpm" => vec![
            "dnf".to_string(),
            "remove".to_string(),
            "-y".to_string(),
            package.to_string(),
        ],
        "zypper" => vec![
            "zypper".to_string(),
            "--non-interactive".to_string(),
            "remove".to_string(),
            package.to_string(),
        ],
        "apk" => vec!["apk".to_string(), "del".to_string(), package.to_string()],
        "pacman" => vec![
            "pacman".to_string(),
            "-Rns".to_string(),
            "--noconfirm".to_string(),
            package.to_string(),
        ],
        "choco" => vec![
            "choco".to_string(),
            "uninstall".to_string(),
            package.to_string(),
            "-y".to_string(),
        ],
        _ => vec![
            manager.to_string(),
            "uninstall".to_string(),
            package.to_string(),
        ],
    };
    if platform::needs_sudo_prefix(elevation) {
        command.insert(0, "sudo".to_string());
        command.insert(1, "-n".to_string());
    }
    command
}

fn manager_version(manager: &str, package: &str) -> Option<String> {
    let output = match manager {
        "brew" => Command::new("brew")
            .args(["list", "--versions", package])
            .output()
            .ok()?,
        "winget" => Command::new("winget")
            .args(["list", "--id", package, "--exact"])
            .output()
            .ok()?,
        "scoop" => Command::new("scoop")
            .args(["info", package])
            .output()
            .ok()?,
        "apt" | "apt-get" => Command::new("dpkg-query")
            .args(["-W", "-f=${Version}", package])
            .output()
            .ok()?,
        "dnf" | "rpm" | "zypper" => Command::new("rpm")
            .args(["-q", "--qf", "%{VERSION}", package])
            .output()
            .ok()?,
        "apk" => Command::new("apk")
            .args(["info", "-v", package])
            .output()
            .ok()?,
        "pacman" => Command::new("pacman").args(["-Q", package]).output().ok()?,
        "choco" => Command::new("choco")
            .args(["list", "--local-only", "--exact", package])
            .output()
            .ok()?,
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
        "brew" | "choco" => text
            .split_whitespace()
            .nth(1)
            .map(str::to_string)
            .or(Some(text)),
        "pacman" => text.split_whitespace().nth(1).map(str::to_string),
        "scoop" => text.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case("version")
                .then(|| value.trim().to_string())
        }),
        "apk" => text
            .strip_prefix(&format!("{package}-"))
            .map(str::to_string)
            .or(Some(text)),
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
    log.progress("Installing", command_progress_label(args), None, None);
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
        .map_err(|err| command_error(&args[0], &err))?;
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
        return Err(command_failure_message(args, &output.status, &stderr));
    }
    Ok(stdout)
}

/// Actionable error for a process that could not be started at all, most
/// commonly a missing package manager or runtime binary on PATH.
pub fn command_error(program: &str, err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::NotFound => format!(
            "Required command '{program}' was not found on PATH. Install it or choose another install method."
        ),
        io::ErrorKind::PermissionDenied => format!(
            "Permission denied while running '{program}'. Check its permissions or choose another install method."
        ),
        _ => format!("Failed to run '{program}': {err}"),
    }
}

/// Actionable error for a command that started but exited non-zero. The tail
/// of stderr is included so package-manager failures are diagnosable.
pub fn command_failure_message(args: &[String], status: &ExitStatus, stderr: &str) -> String {
    let program = args.first().map(String::as_str).unwrap_or("command");
    let detail = stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("");
    if detail.is_empty() {
        format!("Command '{program}' failed ({status}): {}", args.join(" "))
    } else {
        format!(
            "Command '{program}' failed ({status}): {} — {detail}",
            args.join(" ")
        )
    }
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
    log.progress("Downloading", "Starting download…", None, None);
    let mut last_report = Instant::now();
    let mut last_logged: Option<Instant> = None;
    let mut last_downloaded: u64 = 0;
    let mut last_total: Option<u64> = None;
    crate::artifact::download(url, path, &mut |downloaded, total| {
        last_downloaded = downloaded;
        last_total = total;
        if last_report.elapsed() >= Duration::from_millis(250) {
            last_report = Instant::now();
            let detail = format_download_progress(downloaded, total);
            log.progress("Downloading", detail.clone(), Some(downloaded), total);
            if last_logged.map_or(true, |at| at.elapsed() >= Duration::from_secs(5)) {
                last_logged = Some(Instant::now());
                log.log(format!("Downloading: {detail}"));
            }
        }
        Ok(())
    })?;
    let detail = format_download_progress(last_downloaded, last_total);
    log.log(format!("Downloaded {detail}."));
    log.progress(
        "Downloading",
        detail,
        Some(last_downloaded),
        last_total.or(Some(last_downloaded)),
    );
    if let Some(expected) = expected_sha256 {
        let actual = file_sha256(path)?;
        if actual != expected {
            let _ = fs::remove_file(path);
            return Err("Downloaded artifact checksum does not match the recipe.".to_string());
        }
    }
    Ok(())
}

fn command_progress_label(args: &[String]) -> String {
    let program = args
        .first()
        .map(|arg| {
            Path::new(arg)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(arg)
        })
        .unwrap_or("command");
    let action = args
        .iter()
        .skip(1)
        .find(|arg| !arg.starts_with('-'))
        .map(String::as_str)
        .unwrap_or("run");
    format!("Running {program} {action}…")
}

fn format_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    let value = bytes as f64;
    if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_download_progress(downloaded: u64, total: Option<u64>) -> String {
    match total {
        Some(total) if total > 0 => {
            let percent = downloaded.saturating_mul(100) / total;
            format!(
                "{} of {} ({percent}%)",
                format_bytes(downloaded),
                format_bytes(total)
            )
        }
        _ => format_bytes(downloaded),
    }
}

fn file_sha256(path: &Path) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|err| format!("Failed to open {}: {err}", path.display()))?;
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
        let file = File::open(archive).map_err(|err| format!("Failed to open archive: {err}"))?;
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
                    let _ = fs::set_permissions(&out, fs::Permissions::from_mode(mode));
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
    let file = File::open(archive).map_err(|err| format!("Failed to open archive: {err}"))?;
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

struct ResolvedUniversal {
    source: String,
    version: Option<String>,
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
    let response = crate::artifact::fetch(
        &format!("https://api.github.com/repos/{repo}/releases/latest"),
        &[],
    )
    .map_err(|err| format!("Could not reach GitHub: {err}"))?;
    if !response.is_success() {
        return Err(format!(
            "GitHub release lookup failed for {repo} ({}).",
            response.status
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
    let response =
        crate::artifact::fetch(&format!("https://github.com/{repo}/releases/latest"), &[])
            .map_err(|err| format!("Could not reach GitHub: {err}"))?;
    if !response.is_success() {
        return Err(format!("GitHub release page returned {}.", response.status));
    }
    let final_url = response
        .final_url
        .as_deref()
        .and_then(|url| reqwest::Url::parse(url).ok());
    let tag = final_url
        .as_ref()
        .and_then(release_tag_from_url)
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
        cargo_install_git_command, classify_early_exit, command_error, command_failure_message,
        command_progress_label, container_diagnostics, container_image, container_run_command,
        exited_during_grace, expand_command, expand_env_vars, expand_paths_in_command,
        format_bytes, format_download_progress, git_clone_commands, git_clone_with_fallback,
        git_ref_is_commit, launch_executables, manager_install, manager_uninstall,
        manual_uninstall_reason, named_volume, parse_inspect_digest, planned_elevation_commands,
        preserve_keep_paths, read_bom, release_tag_from_url, resolve_start_command,
        restore_keep_paths, run_exec_health_output, script_command, set_uninstall_identity,
        stored_identity, universal_bundle_identity, volume_is_protected, write_bom, Bom,
        EarlyExitKind, MethodContext, StoredIdentity,
    };
    use crate::catalog::{ImageSpec, Method, MethodKind, Recipe};
    use crate::db::InstalledApp;
    use serde_json::json;

    #[test]
    fn reads_the_release_tag_from_the_web_redirect() {
        let url =
            reqwest::Url::parse("https://github.com/storytold/craft-anything/releases/tag/v0.6.1")
                .unwrap();
        assert_eq!(release_tag_from_url(&url).as_deref(), Some("v0.6.1"));
        let repo_page =
            reqwest::Url::parse("https://github.com/storytold/craft-anything/releases").unwrap();
        assert!(release_tag_from_url(&repo_page).is_none());
    }

    #[test]
    fn formats_download_progress_with_and_without_total() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(
            format_download_progress(1_048_576, Some(4_194_304)),
            "1.0 MB of 4.0 MB (25%)"
        );
        assert_eq!(format_download_progress(2048, None), "2.0 KB");
        assert_eq!(format_download_progress(10, Some(0)), "10 B");
    }

    #[test]
    fn labels_a_running_command_for_progress() {
        let args = vec![
            "/usr/bin/flatpak".to_string(),
            "install".to_string(),
            "--user".to_string(),
            "org.example.App".to_string(),
        ];
        assert_eq!(command_progress_label(&args), "Running flatpak install…");
        assert_eq!(command_progress_label(&[]), "Running command run…");
    }

    #[test]
    fn package_executable_is_used_as_the_default_start() {
        let recipe: Recipe = serde_json::from_value(json!({
            "id": "demo",
            "name": "Demo",
            "platforms": ["linux-x86_64"],
            "methods": [{
                "id": "brew",
                "kind": "package-manager",
                "when": { "os": ["linux"], "arch": ["x86_64"] },
                "version": { "type": "registry", "package": "demo" },
                "uninstall": { "native": true },
                "package": { "manager": "brew", "package": "demo", "executable": "demo" }
            }]
        }))
        .unwrap();
        let method = &recipe.methods[0];
        let record = InstalledApp {
            app_id: "demo".to_string(),
            version: "1.0.0".to_string(),
            install_dir: "demo".to_string(),
            method: "package-manager".to_string(),
            state: "stopped".to_string(),
            managed: true,
            method_id: Some("brew".to_string()),
            method_kind: Some("package-manager".to_string()),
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
            vec!["demo".to_string()]
        );
    }

    #[test]
    fn service_command_takes_precedence_over_launch() {
        let recipe: Recipe = serde_json::from_value(json!({
            "id": "demo",
            "name": "Demo",
            "platforms": ["linux-x86_64"],
            "methods": [{
                "id": "release",
                "kind": "release",
                "when": { "os": ["linux"], "arch": ["x86_64"] },
                "source": { "repo": "owner/repo", "asset": { "linux-x86_64": "demo.tar.gz" } },
                "version": { "type": "github-release", "repo": "owner/repo" },
                "uninstall": { "remove_paths": ["{app_dir}"] },
                "launch": ["{install_dir}/bin/demo"],
                "service": {
                    "command": ["{install_dir}/bin/demo", "serve"],
                    "health_url": "http://127.0.0.1:1/health"
                }
            }]
        }))
        .unwrap();
        let method = &recipe.methods[0];
        let record = InstalledApp {
            app_id: "demo".to_string(),
            version: "1.0.0".to_string(),
            install_dir: "/tmp/easyai/apps/demo".to_string(),
            method: "release".to_string(),
            state: "stopped".to_string(),
            managed: true,
            method_id: Some("release".to_string()),
            method_kind: Some("release".to_string()),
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
            vec![
                "/tmp/easyai/apps/demo/bin/demo".to_string(),
                "serve".to_string()
            ]
        );
    }

    #[test]
    fn inferred_usage_launch_is_used_as_the_default_start() {
        let recipe: Recipe = serde_json::from_value(json!({
            "id": "demo",
            "name": "Demo",
            "platforms": ["linux-x86_64"],
            "usage": {
                "launch": { "command": "{install_dir}/bin/demo serve", "source": "artifact" }
            },
            "methods": [{
                "id": "release",
                "kind": "release",
                "when": { "os": ["linux"], "arch": ["x86_64"] },
                "source": { "repo": "owner/repo", "asset": { "linux-x86_64": "demo.tar.gz" } },
                "version": { "type": "github-release", "repo": "owner/repo" },
                "uninstall": { "remove_paths": ["{app_dir}"] }
            }]
        }))
        .unwrap();
        let method = &recipe.methods[0];
        let record = InstalledApp {
            app_id: "demo".to_string(),
            version: "1.0.0".to_string(),
            install_dir: "/tmp/easyai/apps/demo".to_string(),
            method: "release".to_string(),
            state: "stopped".to_string(),
            managed: true,
            method_id: Some("release".to_string()),
            method_kind: Some("release".to_string()),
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
            vec![
                "/tmp/easyai/apps/demo/bin/demo".to_string(),
                "serve".to_string()
            ]
        );
    }

    #[test]
    fn language_executable_is_used_as_the_default_start() {
        let recipe: Recipe = serde_json::from_value(json!({
            "id": "demo",
            "name": "Demo",
            "platforms": ["linux-x86_64"],
            "methods": [{
                "id": "npm",
                "kind": "language",
                "when": { "os": ["linux"], "arch": ["x86_64"] },
                "version": { "type": "npm", "package": "demo" },
                "uninstall": { "native": true },
                "language": {
                    "ecosystem": "npm",
                    "package": "demo",
                    "executable": "{install_dir}/node_modules/.bin/demo"
                }
            }]
        }))
        .unwrap();
        let method = &recipe.methods[0];
        let record = InstalledApp {
            app_id: "demo".to_string(),
            version: "1.0.0".to_string(),
            install_dir: "/tmp/easyai/apps/demo".to_string(),
            method: "language".to_string(),
            state: "stopped".to_string(),
            managed: true,
            method_id: Some("npm".to_string()),
            method_kind: Some("language".to_string()),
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
            vec!["/tmp/easyai/apps/demo/node_modules/.bin/demo".to_string()]
        );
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
    fn relocated_appimage_is_found_through_integrated_desktop_entry() {
        use super::integrated_appimage_for;
        let root = std::env::temp_dir().join(format!(
            "easyai-integrated-appimage-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let applications = root.join("applications");
        let launcher = root.join("Applications");
        std::fs::create_dir_all(&applications).unwrap();
        std::fs::create_dir_all(&launcher).unwrap();
        let moved = launcher.join("app_4f809fb2d673f41dd4d1a77e1ed815b5.AppImage");
        std::fs::write(&moved, b"appimage").unwrap();
        std::fs::write(
            applications.join("appimagekit_775216308af26b52f1665213725c67d3-Craft_Anything.desktop"),
            format!(
                "[Desktop Entry]\nName=Craft Anything (0.7.0)\nExec=\"{}\" %F\n\n[Desktop Action AppImageLauncher-Remove-AppImage]\nExec=/opt/appimageluncher/remove \"{}\"\n",
                moved.display(),
                moved.display()
            ),
        )
        .unwrap();

        let recipe: Recipe = serde_json::from_value(json!({
            "id": "storytold-craft-anything",
            "name": "Craft Anything",
            "platforms": ["linux-x86_64"],
            "methods": [{
                "id": "appimage",
                "kind": "universal",
                "when": { "os": ["linux"], "arch": ["x86_64"] },
                "source": { "repo": "storytold/craft-anything", "asset": { "linux-x86_64": "craft-anything-{version}-linux-x86_64.AppImage" } },
                "version": { "type": "github-release", "repo": "storytold/craft-anything" },
                "uninstall": { "remove_paths": ["{app_dir}"] },
                "universal": { "format": "appimage", "ref": "craft-anything-{version}-linux-x86_64.AppImage" }
            }]
        }))
        .unwrap();
        let ctx = MethodContext {
            recipe: &recipe,
            method: &recipe.methods[0],
            app_data: &root,
            install_root: None,
            platform: "linux-x86_64",
        };

        assert_eq!(integrated_appimage_for(&applications, &ctx), Some(moved));
        std::fs::remove_dir_all(&root).unwrap();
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
        let override_command = vec!["{install_dir}/demo".to_string(), "serve".to_string()];
        assert_eq!(
            resolve_start_command(&ctx, &record, Some(&override_command)).unwrap(),
            vec!["/tmp/demo/demo".to_string(), "serve".to_string()]
        );
    }

    #[test]
    #[cfg(unix)]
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
    #[cfg(unix)]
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
    #[cfg(unix)]
    fn detects_launch_binary_by_app_name() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("easyai-launch-test-{}", std::process::id()));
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
    #[cfg(unix)]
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
    #[cfg(unix)]
    fn keeps_waiting_when_the_process_is_still_alive() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let status =
            exited_during_grace(&mut child, std::time::Duration::from_millis(100)).unwrap();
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
        let command =
            container_run_command(&method, "docker", "easyai-ollama", "ollama/ollama:latest");
        let joined = command.join(" ");
        assert!(joined.contains("docker run -d --name easyai-ollama"));
        assert!(joined.contains("--restart unless-stopped"));
        assert!(joined.contains("-p 11434:11434"));
        assert!(joined.contains("-v ollama:/root/.ollama"));
        assert!(joined.contains("--gpus all"));
        assert!(joined.ends_with("ollama/ollama:latest"));
    }

    #[test]
    fn builds_rocm_container_run_command() {
        let mut method = container_method();
        method.image.as_mut().unwrap().gpu = Some("rocm".to_string());
        let command = container_run_command(&method, "docker", "easyai-demo", "demo/demo:latest");
        let joined = command.join(" ");
        assert!(joined.contains("--device /dev/kfd"));
        assert!(joined.contains("--device /dev/dri"));
        assert!(joined.contains("--group-add video"));
    }

    #[test]
    fn distinguishes_git_tags_from_commits() {
        assert!(git_ref_is_commit("0123abc"));
        assert!(git_ref_is_commit(
            "0123456789abcdef0123456789abcdef01234567"
        ));
        assert!(!git_ref_is_commit("v1.2.3"));
        assert!(!git_ref_is_commit("main"));
    }

    #[test]
    fn expands_build_prefix() {
        let command = vec![
            "make".to_string(),
            "install".to_string(),
            "PREFIX={prefix}".to_string(),
        ];
        assert_eq!(
            expand_paths_in_command(
                &command,
                std::path::Path::new("/app"),
                std::path::Path::new("/app/src"),
                Some("/opt/demo")
            ),
            vec!["make", "install", "PREFIX=/opt/demo"]
        );
        assert_eq!(
            expand_paths_in_command(
                &command,
                std::path::Path::new("/app"),
                std::path::Path::new("/app/src"),
                None
            )[2],
            "PREFIX=/app"
        );
    }

    #[test]
    fn builds_script_interpreter_commands() {
        assert_eq!(
            script_command("sh", std::path::Path::new("/tmp/install.script")).unwrap(),
            vec!["sh", "/tmp/install.script"]
        );
        assert_eq!(
            script_command("pwsh", std::path::Path::new("/tmp/install.script")).unwrap(),
            vec!["pwsh", "-NoProfile", "-File", "/tmp/install.script"]
        );
        assert!(script_command("fish", std::path::Path::new("/tmp/install.script")).is_err());
    }

    #[test]
    fn expands_home_and_environment_variables() {
        std::env::set_var("EASYAI_UNINSTALL_TEST", "/tmp/easyai-test");
        assert_eq!(
            expand_env_vars("$EASYAI_UNINSTALL_TEST/app"),
            "/tmp/easyai-test/app"
        );
        assert_eq!(
            expand_env_vars("${EASYAI_UNINSTALL_TEST}/app"),
            "/tmp/easyai-test/app"
        );
        std::env::remove_var("EASYAI_UNINSTALL_TEST");
    }

    #[test]
    fn protects_container_volumes_by_name_or_mount_path() {
        assert!(volume_is_protected(
            "ollama:/root/.ollama",
            "ollama",
            &["ollama".to_string()]
        ));
        assert!(volume_is_protected(
            "ollama:/root/.ollama",
            "ollama",
            &["/root/.ollama".to_string()]
        ));
        assert!(!volume_is_protected(
            "ollama:/root/.ollama",
            "ollama",
            &["/var/lib/other".to_string()]
        ));
    }

    #[test]
    fn identifies_named_container_volumes() {
        assert_eq!(
            named_volume("ollama:/root/.ollama").as_deref(),
            Some("ollama")
        );
        assert_eq!(named_volume("/host/data:/data"), None);
        assert_eq!(named_volume("./data:/data"), None);
        assert_eq!(named_volume("scratch"), Some("scratch".to_string()));
    }

    #[test]
    fn preserves_keep_paths_during_directory_removal() {
        let root = std::env::temp_dir().join(format!("easyai-keep-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data/models")).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join("data/models/model.bin"), b"model").unwrap();
        std::fs::write(root.join("bin/app"), b"app").unwrap();

        let preserved = preserve_keep_paths(&root, &[root.join("data")], "demo").unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        restore_keep_paths(&root, preserved).unwrap();

        assert!(root.join("data/models/model.bin").exists());
        assert!(!root.join("bin").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stores_and_reads_uninstall_identity_from_provenance() {
        let mut app = InstalledApp {
            app_id: "demo".to_string(),
            version: "1".to_string(),
            install_dir: "/tmp/demo".to_string(),
            method: "universal".to_string(),
            state: "stopped".to_string(),
            managed: true,
            method_id: Some("deb".to_string()),
            method_kind: Some("universal".to_string()),
            provenance_json: Some("{}".to_string()),
            bom_path: None,
        };
        set_uninstall_identity(
            &mut app,
            &StoredIdentity {
                format: Some("deb".to_string()),
                package: Some("demo".to_string()),
                manager: Some("apt-get".to_string()),
                app_id: None,
            },
        )
        .unwrap();
        let identity = stored_identity(&app);
        assert_eq!(identity.package.as_deref(), Some("demo"));
        assert_eq!(identity.manager.as_deref(), Some("apt-get"));
    }

    #[test]
    fn derives_identity_from_universal_bundle_name() {
        let universal: crate::catalog::UniversalSpec = serde_json::from_value(json!({
            "format": "snap",
            "ref": "demo_{version}_amd64.snap",
            "asset": "demo_{version}_amd64.snap"
        }))
        .unwrap();
        assert_eq!(
            universal_bundle_identity(&universal).as_deref(),
            Some("demo")
        );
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
                &[
                    "{install_dir}/bin/demo".to_string(),
                    "{app_dir}/x".to_string()
                ],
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
        assert_eq!(
            manager_install("scoop", "demo", None, false),
            vec!["scoop", "install", "demo"]
        );
        assert_eq!(
            manager_install("zypper", "demo", None, false),
            vec!["zypper", "--non-interactive", "install", "demo"]
        );
        assert_eq!(
            manager_install("apk", "demo", None, false),
            vec!["apk", "add", "demo"]
        );
        assert_eq!(
            manager_uninstall("choco", "demo", false),
            vec!["choco", "uninstall", "demo", "-y"]
        );
    }

    #[test]
    fn pins_container_digest() {
        let spec: ImageSpec = serde_json::from_value(json!({
            "image": "demo/demo",
            "digest": "sha256:abc"
        }))
        .unwrap();
        assert_eq!(container_image(&spec).unwrap(), "demo/demo@sha256:abc");
    }

    #[test]
    fn extracts_zip_and_tar_gz_archives() {
        let directory =
            std::env::temp_dir().join(format!("easyai-extract-test-{}", std::process::id()));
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(
                std::fs::metadata(zip_out.join("bin/app"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111
                    != 0
            );
        }

        let tar_path = directory.join("bundle.tar.gz");
        {
            let file = std::fs::File::create(&tar_path).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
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
        let directory =
            std::env::temp_dir().join(format!("easyai-bom-test-{}", std::process::id()));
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

    #[test]
    fn command_errors_distinguish_missing_manager_from_failed_command() {
        let missing = command_error(
            "winget",
            &std::io::Error::new(std::io::ErrorKind::NotFound, "no such file"),
        );
        assert!(
            missing.contains("Required command 'winget' was not found"),
            "{missing}"
        );
        assert!(
            missing.contains("choose another install method"),
            "{missing}"
        );
        let denied = command_error(
            "brew",
            &std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        );
        assert!(
            denied.contains("Permission denied while running 'brew'"),
            "{denied}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn command_failure_message_includes_status_and_stderr_tail() {
        let status = std::process::Command::new("sh")
            .args(["-c", "echo first >&2; echo last-line >&2; exit 7"])
            .status()
            .unwrap();
        let message = command_failure_message(
            &[
                "apt-get".to_string(),
                "install".to_string(),
                "demo".to_string(),
            ],
            &status,
            "first\nlast-line\n",
        );
        assert!(message.contains("apt-get"), "{message}");
        assert!(message.contains("install demo"), "{message}");
        assert!(message.contains("last-line"), "{message}");
        assert!(message.contains("7"), "{message}");
    }

    #[test]
    fn parses_image_inspect_digests() {
        assert_eq!(
            parse_inspect_digest("ollama/ollama@sha256:abc123"),
            Some("sha256:abc123".to_string())
        );
        assert_eq!(
            parse_inspect_digest("sha256:def456"),
            Some("sha256:def456".to_string())
        );
        assert_eq!(parse_inspect_digest("not-a-digest"), None);
    }

    #[test]
    fn plans_elevated_commands_for_display() {
        let method: Method = serde_json::from_value(json!({
            "id": "apt",
            "kind": "package-manager",
            "elevation": true,
            "package": { "manager": "apt-get", "package": "demo" }
        }))
        .unwrap();
        let commands = planned_elevation_commands(&method);
        assert_eq!(commands.len(), 1);
        assert!(
            commands[0].contains("apt-get install -y demo"),
            "{commands:?}"
        );
        #[cfg(unix)]
        if !crate::platform::is_elevated() {
            assert!(commands[0].starts_with("sudo -n "), "{commands:?}");
        }

        let script: Method = serde_json::from_value(json!({
            "id": "script",
            "kind": "script",
            "elevation": true,
            "script": { "url": "https://example.com/install.sh", "shell": "sh" }
        }))
        .unwrap();
        let commands = planned_elevation_commands(&script);
        assert_eq!(commands.len(), 1);
        assert!(
            commands[0].contains("sh <downloaded install script>"),
            "{commands:?}"
        );

        let plain: Method = serde_json::from_value(json!({
            "id": "winget",
            "kind": "package-manager",
            "elevation": false,
            "package": { "manager": "winget", "package": "Demo.App" }
        }))
        .unwrap();
        assert!(planned_elevation_commands(&plain).is_empty());
    }

    #[test]
    fn marks_desktop_installers_as_manual_uninstall() {
        let dmg: Method = serde_json::from_value(json!({
            "id": "dmg",
            "kind": "universal",
            "universal": { "format": "dmg", "ref": "Demo.dmg" }
        }))
        .unwrap();
        let reason = manual_uninstall_reason(&dmg).unwrap();
        assert!(reason.contains("manual"), "{reason}");
        assert!(reason.contains("dmg"), "{reason}");

        let msi: Method = serde_json::from_value(json!({
            "id": "msi",
            "kind": "universal",
            "uninstall": { "command": ["msiexec", "/x", "Demo.msi"] },
            "universal": { "format": "msi", "ref": "Demo.msi" }
        }))
        .unwrap();
        assert!(manual_uninstall_reason(&msi).is_none());

        let appimage: Method = serde_json::from_value(json!({
            "id": "appimage",
            "kind": "universal",
            "universal": { "format": "appimage", "ref": "Demo.AppImage" }
        }))
        .unwrap();
        assert!(manual_uninstall_reason(&appimage).is_none());
    }

    #[test]
    fn winget_and_choco_uninstall_commands_are_supported() {
        let winget = manager_uninstall("winget", "Anthropic.Claude", false);
        assert_eq!(
            winget,
            vec![
                "winget",
                "uninstall",
                "--id",
                "Anthropic.Claude",
                "--exact",
                "--silent"
            ]
        );
        let choco = manager_uninstall("choco", "nodejs", false);
        assert_eq!(choco, vec!["choco", "uninstall", "nodejs", "-y"]);
        #[cfg(unix)]
        {
            let elevated = manager_uninstall("choco", "nodejs", true);
            if !crate::platform::is_elevated() {
                assert_eq!(elevated[0], "sudo");
            }
        }
    }

    #[test]
    fn cargo_install_uses_tag_for_tags_and_rev_for_commits() {
        let app_dir = std::path::Path::new("/tmp/demo");
        let tag =
            cargo_install_git_command(app_dir, "https://example.com/repo.git", "v1.2.3", "demo");
        assert!(tag.contains(&"--tag".to_string()));
        assert!(!tag.contains(&"--rev".to_string()));
        assert!(tag.contains(&"v1.2.3".to_string()));
        let commit =
            cargo_install_git_command(app_dir, "https://example.com/repo.git", "0123abc", "demo");
        assert!(commit.contains(&"--rev".to_string()));
        assert!(!commit.contains(&"--tag".to_string()));
    }

    #[test]
    fn shallow_clone_failure_falls_back_to_full_clone_and_checkout() {
        let dir =
            std::env::temp_dir().join(format!("easyai-git-fallback-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let checkout = dir.join("src");
        let calls = std::cell::RefCell::new(Vec::new());
        let mut run = |args: &[String]| {
            calls.borrow_mut().push(args.to_vec());
            if args.iter().any(|arg| arg == "--depth") {
                std::fs::create_dir_all(&checkout).unwrap();
                std::fs::write(checkout.join("partial"), "partial").unwrap();
                return Err("shallow clone failed".to_string());
            }
            Ok(String::new())
        };
        git_clone_with_fallback(
            "https://example.com/repo.git",
            "0123abc",
            &checkout,
            &mut run,
        )
        .unwrap();
        let calls = calls.borrow();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].contains(&"--depth".to_string()));
        assert_eq!(calls[1][1], "clone");
        assert!(!calls[1].contains(&"--depth".to_string()));
        assert_eq!(calls[2][1], "-C");
        assert_eq!(calls[2].last().unwrap(), "0123abc");
        assert!(!checkout.join("partial").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn successful_shallow_clone_does_not_fall_back() {
        let dir =
            std::env::temp_dir().join(format!("easyai-git-shallow-test-{}", std::process::id()));
        let checkout = dir.join("src");
        let mut count = 0;
        let mut run = |_: &[String]| {
            count += 1;
            Ok(String::new())
        };
        git_clone_with_fallback(
            "https://example.com/repo.git",
            "v1.0.0",
            &checkout,
            &mut run,
        )
        .unwrap();
        assert_eq!(count, 1);
        let (shallow, full, checkout_ref) =
            git_clone_commands("https://example.com/repo.git", "v1.0.0", &checkout);
        assert!(shallow.contains(&"--branch".to_string()));
        assert_eq!(full[1], "clone");
        assert_eq!(checkout_ref[3], "checkout");
    }

    #[test]
    fn container_diagnostics_requires_a_container_method() {
        let method: Method = serde_json::from_value(json!({
            "id": "release",
            "kind": "release"
        }))
        .unwrap();
        let error =
            container_diagnostics(std::path::Path::new("/tmp"), None, "demo", &method).unwrap_err();
        assert!(error.contains("container"), "{error}");
    }

    #[test]
    fn container_diagnostics_reports_missing_runtime() {
        let method: Method = serde_json::from_value(json!({
            "id": "container",
            "kind": "container",
            "image": { "image": "demo/demo", "tag": "latest", "runtime": "easyai-missing-runtime" }
        }))
        .unwrap();
        let error =
            container_diagnostics(std::path::Path::new("/tmp"), None, "demo", &method).unwrap_err();
        assert!(
            error.contains("Required command 'easyai-missing-runtime' was not found"),
            "{error}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn container_diagnostics_reads_status_and_logs() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("easyai-container-diag-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = dir.join("fake-docker");
        std::fs::write(
            &runtime,
            b"#!/bin/sh\nif [ \"$1\" = inspect ]; then echo running; exit 0; fi\nif [ \"$1\" = logs ]; then echo hello-from-container; exit 0; fi\nexit 1\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&runtime).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&runtime, permissions).unwrap();
        let method: Method = serde_json::from_value(json!({
            "id": "container",
            "kind": "container",
            "image": { "image": "demo/demo", "tag": "latest", "runtime": runtime.to_string_lossy() }
        }))
        .unwrap();
        let diagnostics = container_diagnostics(&dir, None, "demo", &method).unwrap();
        assert_eq!(diagnostics.container, "easyai-demo");
        assert_eq!(diagnostics.status, "running");
        assert!(diagnostics.running);
        assert!(diagnostics.logs.contains("hello-from-container"));
        assert!(diagnostics.diagnosis.contains("running"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
