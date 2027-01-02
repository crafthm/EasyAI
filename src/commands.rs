use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;

use crate::bundle::BundleEntry;
use crate::catalog::{
    self, DetachMode, HealthCheck, Method, Provenance, Recipe, RecipePreview, Service, StopSpec,
};
use crate::db::{self, JobRecord};
use crate::jobs::{self, JobLogger, Phase};
use crate::lanscan::{self, LanScanResult, SshCredentials};
use crate::lifecycle::{self, AppDetail, AppSummary};
use crate::probe;
use crate::resolve::{self, InstallPlan, MethodSettings, Preferences, TIERS};
use crate::tools::{self, ToolSpec};
use crate::update::{self, UpdateStatus};
use crate::usage::{self, DetectedEntry, UsageReport};
use crate::usage_infer;
use crate::AppState;

fn authorize(
    tool: &str,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<String, String> {
    let origin = origin.unwrap_or_else(|| "ui".to_string());
    let confirmed = confirmed.unwrap_or(origin == "ui");
    tools::authorize(tool, &origin, confirmed)?;
    Ok(origin)
}

fn load_method_settings(db_path: &Path) -> MethodSettings {
    db::get_setting(db_path, "method_tiers")
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn plan_for(
    db_path: &Path,
    app_data: &Path,
    install_root: Option<&Path>,
    app_id: &str,
    method_id: Option<String>,
    allow_advanced: bool,
    allow_elevation: bool,
    upgrade: bool,
) -> Result<(Recipe, Method, InstallPlan), String> {
    let recipe = catalog::find(app_data, app_id)?.recipe;
    let profile = probe::collect(app_data)?;
    let existing = probe::find_existing(&recipe, &profile, app_data, install_root);
    let preferences = Preferences {
        allow_elevation,
        allow_advanced,
        preferred_method: method_id,
        // An upgrade deliberately replaces the installed copy, so the resolver
        // must not settle on "adopt" and block the install.
        replace_existing: upgrade,
        settings: load_method_settings(db_path),
    };
    let plan = resolve::resolve(&recipe, &profile, &preferences, &existing)?;
    let method = recipe
        .method(&plan.method_id)
        .cloned()
        .ok_or_else(|| format!("Unknown method '{}'.", plan.method_id))?;
    Ok((recipe, method, plan))
}

fn installed_context(
    db_path: &Path,
    app_data: &Path,
    app_id: &str,
) -> Result<(Recipe, Method, db::InstalledApp), String> {
    let recipe = catalog::find(app_data, app_id)?.recipe;
    let record = db::get_installed(db_path, app_id)
        .map_err(|err| format!("Failed to load application state: {err}"))?
        .ok_or_else(|| "The application is not installed.".to_string())?;
    let method = lifecycle::method_for(&recipe, &record)
        .cloned()
        .ok_or_else(|| "The installed method is no longer present in the recipe.".to_string())?;
    Ok((recipe, method, record))
}

fn installed_method(
    db_path: &Path,
    app_data: &Path,
    app_id: &str,
) -> Result<(Recipe, Method, String), String> {
    let (recipe, method, _) = installed_context(db_path, app_data, app_id)?;
    let method_id = method.id.clone();
    Ok((recipe, method, method_id))
}

#[allow(clippy::too_many_arguments)]
async fn run_job<F>(
    app: AppHandle,
    state: State<'_, AppState>,
    tool: &'static str,
    job_kind: &'static str,
    phase: Phase,
    app_id: String,
    method_id: String,
    plan_json: Option<String>,
    origin: Option<String>,
    confirmed: Option<bool>,
    work: F,
) -> Result<(), String>
where
    F: FnOnce(
            &AppHandle,
            &Path,
            &Path,
            Option<&Path>,
            &Recipe,
            &Method,
            &mut JobLogger,
        ) -> Result<(), String>
        + Send
        + 'static,
{
    let origin = authorize(tool, origin, confirmed)?;
    let db_path = state.db_path.clone();
    let app_data = state.app_data_dir.clone();
    let install_root = state.install_root.clone();
    let jobs = Arc::clone(&state.jobs);

    let guard = jobs.try_begin(&app_id, phase)?;
    jobs::emit_state(&app, &app_id, phase.state(), None, true);

    let job_app_id = app_id.clone();
    let job_method_id = method_id.clone();
    let app_for_job = app.clone();
    let jobs_for_job = Arc::clone(&jobs);
    tauri::async_runtime::spawn_blocking(move || {
        let guard = guard;
        let mut log = JobLogger::create(
            jobs::tauri_sink(&app_for_job),
            &db_path,
            &probe::logs_dir(&app_data),
            &job_app_id,
            job_kind,
            &origin,
            Some(&job_method_id),
            plan_json.as_deref(),
        )?;
        let result = (|| {
            let recipe = catalog::find(&app_data, &job_app_id)?.recipe;
            let method = recipe
                .method(&job_method_id)
                .ok_or_else(|| format!("Unknown method '{job_method_id}'."))?;
            work(
                &app_for_job,
                &db_path,
                &app_data,
                install_root.as_deref(),
                &recipe,
                method,
                &mut log,
            )
        })();
        if result.is_err() {
            drop(guard);
            match phase {
                Phase::Installing => {
                    jobs::emit_state(&app_for_job, &job_app_id, "not_installed", None, true)
                }
                _ => {
                    let _ =
                        lifecycle::refresh_states(&app_for_job, &db_path, &app_data, &jobs_for_job);
                }
            }
        }
        log.finish(result)
    })
    .await
    .map_err(|err| format!("{job_kind} task failed: {err}"))?
}

#[tauri::command]
pub async fn list_apps(state: State<'_, AppState>) -> Result<Vec<AppSummary>, String> {
    let db_path = state.db_path.clone();
    let app_data = state.app_data_dir.clone();
    let jobs = Arc::clone(&state.jobs);
    tauri::async_runtime::spawn_blocking(move || lifecycle::list_apps(&db_path, &app_data, &jobs))
        .await
        .map_err(|err| format!("Failed to list applications: {err}"))?
}

#[tauri::command]
pub async fn get_app_detail(
    state: State<'_, AppState>,
    app_id: String,
) -> Result<AppDetail, String> {
    let db_path = state.db_path.clone();
    let app_data = state.app_data_dir.clone();
    let jobs = Arc::clone(&state.jobs);
    tauri::async_runtime::spawn_blocking(move || {
        lifecycle::get_app_detail(&db_path, &app_data, &jobs, &app_id)
    })
    .await
    .map_err(|err| format!("Failed to load application details: {err}"))?
}

#[tauri::command]
pub async fn plan_install(
    state: State<'_, AppState>,
    app_id: String,
    method_id: Option<String>,
    allow_advanced: Option<bool>,
    allow_elevation: Option<bool>,
    upgrade: Option<bool>,
) -> Result<InstallPlan, String> {
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    let install_root = state.install_root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        plan_for(
            &db_path,
            &app_data,
            install_root.as_deref(),
            &app_id,
            method_id,
            allow_advanced.unwrap_or(false),
            allow_elevation.unwrap_or(false),
            upgrade.unwrap_or(false),
        )
        .map(|(_, _, plan)| plan)
    })
    .await
    .map_err(|err| format!("Failed to plan the installation: {err}"))?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn install_app(
    app: AppHandle,
    state: State<'_, AppState>,
    app_id: String,
    method_id: Option<String>,
    allow_advanced: Option<bool>,
    allow_elevation: Option<bool>,
    upgrade: Option<bool>,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<(), String> {
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    let install_root = state.install_root.clone();
    let requested = app_id.clone();
    let (method_id, plan_json) = tauri::async_runtime::spawn_blocking(move || {
        let (_, method, plan) = plan_for(
            &db_path,
            &app_data,
            install_root.as_deref(),
            &requested,
            method_id,
            allow_advanced.unwrap_or(false),
            allow_elevation.unwrap_or(false),
            upgrade.unwrap_or(false),
        )?;
        if plan.action == "adopt" {
            return Err(format!(
                "The application is already installed through method '{}'. Use the existing installation.",
                plan.method_id
            ));
        }
        if plan.needs_elevation && !allow_elevation.unwrap_or(false) {
            return Err("This method requires elevation, which is not enabled.".to_string());
        }
        let plan_json = serde_json::to_string(&plan)
            .map_err(|err| format!("Failed to serialize the install plan: {err}"))?;
        Ok::<_, String>((method.id, plan_json))
    })
    .await
    .map_err(|err| format!("Failed to plan the installation: {err}"))??;

    run_job(
        app,
        state,
        "install_app",
        "install",
        Phase::Installing,
        app_id,
        method_id,
        Some(plan_json),
        origin,
        confirmed,
        |app, db_path, app_data, install_root, recipe, method, log| {
            lifecycle::install(app, db_path, app_data, install_root, recipe, method, log)
        },
    )
    .await
}

#[tauri::command]
pub async fn start_app(
    app: AppHandle,
    state: State<'_, AppState>,
    app_id: String,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<(), String> {
    let (_, _, method_id) = installed_method(&state.db_path, &state.app_data_dir, &app_id)?;
    run_job(
        app,
        state,
        "start_app",
        "start",
        Phase::Starting,
        app_id,
        method_id,
        None,
        origin,
        confirmed,
        |app, db_path, app_data, install_root, recipe, method, log| {
            lifecycle::start(app, db_path, app_data, install_root, recipe, method, log)
        },
    )
    .await
}

#[tauri::command]
pub async fn stop_app(
    app: AppHandle,
    state: State<'_, AppState>,
    app_id: String,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<(), String> {
    let (_, _, method_id) = installed_method(&state.db_path, &state.app_data_dir, &app_id)?;
    run_job(
        app,
        state,
        "stop_app",
        "stop",
        Phase::Stopping,
        app_id,
        method_id,
        None,
        origin,
        confirmed,
        |app, db_path, app_data, install_root, recipe, method, log| {
            lifecycle::stop(app, db_path, app_data, install_root, recipe, method, log)
        },
    )
    .await
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UninstallPreview {
    pub paths: Vec<String>,
    pub keep_paths: Vec<String>,
    pub package: Option<String>,
    pub container: Option<String>,
    pub image: Option<String>,
    pub volumes: Vec<String>,
    pub manual_uninstall: Option<String>,
    pub needs_elevation: bool,
}

#[tauri::command]
pub async fn uninstall_preview(
    state: State<'_, AppState>,
    app_id: String,
) -> Result<UninstallPreview, String> {
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    let install_root = state.install_root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let recipe = catalog::find(&app_data, &app_id)?.recipe;
        let record = db::get_installed(&db_path, &app_id)
            .map_err(|err| format!("Failed to load application state: {err}"))?
            .ok_or_else(|| "The application is not installed.".to_string())?;
        let method = lifecycle::method_for(&recipe, &record).ok_or_else(|| {
            "The installed method is no longer present in the recipe.".to_string()
        })?;
        let app_dir = probe::app_dir(&app_data, install_root.as_deref(), &app_id);
        let expand = |path: &str| {
            path.replace("{app_dir}", &app_dir.to_string_lossy())
                .replace("{install_dir}", &record.install_dir)
        };
        let uninstall = method.uninstall.as_ref();
        let mut paths: Vec<String> = uninstall
            .map(|item| item.remove_paths.iter().map(|path| expand(path)).collect())
            .unwrap_or_default();
        if !matches!(
            method.kind,
            crate::catalog::MethodKind::PackageManager
                | crate::catalog::MethodKind::Container
                | crate::catalog::MethodKind::Universal
        ) {
            paths.push(app_dir.to_string_lossy().to_string());
        }
        let image = method
            .image
            .as_ref()
            .map(|image| match (&image.tag, &image.digest) {
                (_, Some(digest)) => format!("{}@{digest}", image.image),
                (Some(tag), None) => format!("{}:{tag}", image.image),
                (None, None) => image.image.clone(),
            });
        Ok(UninstallPreview {
            paths,
            keep_paths: uninstall
                .map(|item| item.keep_paths.iter().map(|path| expand(path)).collect())
                .unwrap_or_default(),
            package: method
                .package
                .as_ref()
                .map(|package| package.package.clone()),
            container: (method.kind == crate::catalog::MethodKind::Container).then(|| {
                method
                    .compose
                    .as_ref()
                    .and_then(|compose| compose.project.clone())
                    .unwrap_or_else(|| format!("easyai-{app_id}"))
            }),
            image,
            volumes: method
                .image
                .as_ref()
                .map(|image| image.volumes.clone())
                .unwrap_or_default(),
            manual_uninstall: crate::methods::manual_uninstall_reason(method),
            needs_elevation: method.elevation,
        })
    })
    .await
    .map_err(|err| format!("Failed to preview uninstall: {err}"))?
}

#[tauri::command]
pub async fn uninstall_app(
    app: AppHandle,
    state: State<'_, AppState>,
    app_id: String,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<(), String> {
    let record = db::get_installed(&state.db_path, &app_id)
        .map_err(|err| format!("Failed to load application state: {err}"))?;
    if record.is_none() {
        jobs::emit_state(&app, &app_id, "not_installed", None, true);
        return Ok(());
    }
    let (_, _, method_id) = installed_method(&state.db_path, &state.app_data_dir, &app_id)?;
    run_job(
        app,
        state,
        "uninstall_app",
        "uninstall",
        Phase::Uninstalling,
        app_id,
        method_id,
        None,
        origin,
        confirmed,
        |app, db_path, app_data, install_root, recipe, method, log| {
            lifecycle::uninstall(app, db_path, app_data, install_root, recipe, method, log)
        },
    )
    .await
}

#[tauri::command]
pub async fn list_jobs(
    state: State<'_, AppState>,
    app_id: String,
) -> Result<Vec<JobRecord>, String> {
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        db::list_jobs(&db_path, &app_id).map_err(|err| format!("Failed to load jobs: {err}"))
    })
    .await
    .map_err(|err| format!("Failed to load jobs: {err}"))?
}

#[tauri::command]
pub async fn get_job_log(state: State<'_, AppState>, job_id: i64) -> Result<String, String> {
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let job = db::get_job(&db_path, job_id)
            .map_err(|err| format!("Failed to load the job: {err}"))?
            .ok_or_else(|| "Job not found.".to_string())?;
        std::fs::read_to_string(&job.log_path)
            .map_err(|err| format!("Failed to read the job log: {err}"))
    })
    .await
    .map_err(|err| format!("Failed to read the job log: {err}"))?
}

#[tauri::command]
pub async fn get_container_diagnostics(
    state: State<'_, AppState>,
    app_id: String,
) -> Result<crate::methods::ContainerDiagnostics, String> {
    let db_path = state.db_path.clone();
    let app_data = state.app_data_dir.clone();
    let install_root = state.install_root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let recipe = catalog::find(&app_data, &app_id)?.recipe;
        let record = db::get_installed(&db_path, &app_id)
            .map_err(|err| format!("Failed to load application state: {err}"))?
            .ok_or_else(|| "The application is not installed.".to_string())?;
        let method = lifecycle::method_for(&recipe, &record).ok_or_else(|| {
            "The installed method is no longer present in the recipe.".to_string()
        })?;
        crate::methods::container_diagnostics(
            &app_data,
            install_root.as_deref(),
            &recipe.id,
            method,
        )
    })
    .await
    .map_err(|err| format!("Failed to load container diagnostics: {err}"))?
}

#[tauri::command]
pub async fn preview_recipe(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
) -> Result<RecipePreview, String> {
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut preview = catalog::preview_recipe(&app_data, &url, Some(&app))?;
        let profile = probe::collect(&app_data)?;
        let settings = load_method_settings(&db_path);
        preview.method_options = resolve::method_options(&preview.recipe, &profile, &settings)
            .into_iter()
            .filter(|option| option.available)
            .collect();
        Ok::<_, String>(preview)
    })
    .await
    .map_err(|err| format!("Failed to preview the recipe: {err}"))?
}

#[tauri::command]
pub async fn import_recipe(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
    sha256: String,
    method_id: Option<String>,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<(), String> {
    authorize("import_recipe", origin, confirmed)?;
    let app_data = state.app_data_dir.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        catalog::import_recipe(&app_data, &url, &sha256, method_id, Some(&app)).map(|_| ())
    })
    .await
    .map_err(|err| format!("Failed to import the recipe: {err}"))?;
    if let Err(err) = &result {
        log::warn!(target: "import", "import failed: {err}");
    }
    result
}

/// Explicitly fetches, verifies and caches the signed community catalog.
/// Normal catalog listing/installation never touches the network; only this
/// action does, and a bad signature or checksum leaves the cached catalog
/// unchanged.
#[tauri::command]
pub async fn sync_community_catalog(
    state: State<'_, AppState>,
) -> Result<crate::signed_catalog::SyncReport, String> {
    let app_data = state.app_data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let index_url = std::env::var("EASYAI_CATALOG_INDEX_URL")
            .unwrap_or_else(|_| crate::signed_catalog::DEFAULT_INDEX_URL.to_string());
        let signature_url = std::env::var("EASYAI_CATALOG_SIGNATURE_URL")
            .unwrap_or_else(|_| crate::signed_catalog::DEFAULT_SIGNATURE_URL.to_string());
        let recipe_base_url = std::env::var("EASYAI_CATALOG_RECIPE_BASE_URL")
            .unwrap_or_else(|_| crate::signed_catalog::DEFAULT_RECIPE_BASE_URL.to_string());
        crate::signed_catalog::sync_community_catalog(
            &app_data,
            &index_url,
            &signature_url,
            &recipe_base_url,
        )
    })
    .await
    .map_err(|err| format!("Failed to sync the community catalog: {err}"))?
}

#[tauri::command]
pub async fn app_method_options(
    state: State<'_, AppState>,
    app_id: String,
) -> Result<resolve::InstallOptions, String> {
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let recipe = catalog::find(&app_data, &app_id)?.recipe;
        let profile = probe::collect(&app_data)?;
        let settings = load_method_settings(&db_path);
        let methods = resolve::method_options(&recipe, &profile, &settings);
        Ok::<_, String>(resolve::InstallOptions {
            default_method_id: recipe.default_method_id.clone(),
            methods,
        })
    })
    .await
    .map_err(|err| format!("Failed to load installation methods: {err}"))?
}

#[tauri::command]
pub async fn remove_app(
    state: State<'_, AppState>,
    app_id: String,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<(), String> {
    authorize("remove_app", origin, confirmed)?;
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if db::get_installed(&db_path, &app_id)
            .map_err(|err| format!("Failed to load application state: {err}"))?
            .is_some()
        {
            return Err("Uninstall the application before removing it.".to_string());
        }
        if catalog::is_imported(&app_data, &app_id) {
            catalog::remove_recipe(&app_data, &app_id)?;
        } else {
            // Bundled recipes live inside the binary, so removal is recorded
            // instead of deleting a file the installer cannot reach.
            catalog::find(&app_data, &app_id)?;
            db::mark_app_removed(&db_path, &app_id)
                .map_err(|err| format!("Failed to remove the application: {err}"))?;
        }
        remove_app_logs(&app_data, &db_path, &app_id);
        Ok(())
    })
    .await
    .map_err(|err| format!("Failed to remove the application: {err}"))?
}

/// Removes the service log and every job log belonging to a removed app.
fn remove_app_logs(app_data: &Path, db_path: &Path, app_id: &str) {
    let service_log = probe::logs_dir(app_data).join(format!("{app_id}-service.log"));
    let _ = std::fs::remove_file(&service_log);
    match db::delete_jobs_for_app(db_path, app_id) {
        Ok(paths) => {
            for path in paths {
                if !path.is_empty() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        Err(err) => log::warn!("Failed to delete job records for {app_id}: {err}"),
    }
}

/// Records a failure reported by the webview in the application log.
#[tauri::command]
pub fn log_ui_error(context: String, message: String) {
    let context: String = context.chars().take(200).collect();
    let message: String = message.chars().take(4000).collect();
    log::warn!(target: "ui", "{context}: {message}");
}

#[tauri::command]
pub async fn save_start_command(
    state: State<'_, AppState>,
    app_id: String,
    command: Vec<String>,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<(), String> {
    authorize("save_start_command", origin, confirmed)?;
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let command: Vec<String> = command
            .into_iter()
            .map(|part| part.trim().to_string())
            .filter(|part| !part.is_empty())
            .collect();
        db::set_start_command(&db_path, &app_id, &command)
            .map_err(|err| format!("Failed to save the start command: {err}"))
    })
    .await
    .map_err(|err| format!("Failed to save the start command: {err}"))?
}

/// Suggests long-running start commands for an installed app by inspecting
/// the help output of its executables. Nothing here is stored automatically.
#[tauri::command]
pub async fn detect_start_commands(
    state: State<'_, AppState>,
    app_id: String,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<Vec<crate::start_detect::StartCandidate>, String> {
    authorize("detect_start_commands", origin, confirmed)?;
    let db_path = state.db_path.clone();
    let app_data = state.app_data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (recipe, _, record) = installed_context(&db_path, &app_data, &app_id)?;
        Ok(crate::start_detect::detect_candidates(
            Path::new(&record.install_dir),
            &recipe.name,
        ))
    })
    .await
    .map_err(|err| format!("Failed to detect start commands: {err}"))?
}

/// Verifies a candidate start command in a bounded sandbox. The UI only
/// offers to save commands that passed this check.
#[tauri::command]
pub async fn test_start_command(
    state: State<'_, AppState>,
    app_id: String,
    command: Vec<String>,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<crate::start_detect::StartVerification, String> {
    authorize("test_start_command", origin, confirmed)?;
    let db_path = state.db_path.clone();
    let app_data = state.app_data_dir.clone();
    let install_root = state.install_root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (_, _, record) = installed_context(&db_path, &app_data, &app_id)?;
        let app_dir = probe::app_dir(&app_data, install_root.as_deref(), &app_id);
        crate::start_detect::verify_command(&command, &record.install_dir, &app_dir)
    })
    .await
    .map_err(|err| format!("Failed to test the start command: {err}"))?
}

/// Persists a verified start contract into an imported recipe, so the health
/// check, detach mode and provenance travel with the app instead of living in
/// a UI-only override.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn apply_start_contract(
    state: State<'_, AppState>,
    app_id: String,
    command: Vec<String>,
    health: HealthCheck,
    detach: DetachMode,
    stop_command: Option<Vec<String>>,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<(), String> {
    authorize("apply_start_contract", origin, confirmed)?;
    let db_path = state.db_path.clone();
    let app_data = state.app_data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if catalog::find(&app_data, &app_id)?.source.is_none() {
            return Err(
                "Bundled recipes cannot be edited; use the Start command override instead."
                    .to_string(),
            );
        }
        let (mut recipe, method, _) = installed_context(&db_path, &app_data, &app_id)?;
        let command: Vec<String> = command
            .into_iter()
            .map(|part| part.trim().to_string())
            .filter(|part| !part.is_empty())
            .collect();
        if command.is_empty() {
            return Err("The start command is empty.".to_string());
        }
        let target = recipe
            .methods
            .iter_mut()
            .find(|item| item.id == method.id)
            .ok_or_else(|| "The installed method is no longer in the recipe.".to_string())?;
        target.manageable = Some(true);
        let stop = match stop_command {
            Some(command) if !command.is_empty() => StopSpec::Command { command },
            _ => StopSpec::ProcessGroup,
        };
        target.service = Some(Service {
            command,
            health_url: String::new(),
            env: HashMap::new(),
            health: Some(health),
            ready_timeout_ms: None,
            detach,
            stop,
            provenance: Some(Provenance {
                source: "user".to_string(),
                confidence: "high".to_string(),
                verified: true,
            }),
        });
        recipe.validate()?;
        catalog::update_imported_recipe(&app_data, &recipe)?;
        db::set_start_command(&db_path, &app_id, &[])
            .map_err(|err| format!("Failed to clear the old start override: {err}"))?;
        Ok(())
    })
    .await
    .map_err(|err| format!("Failed to apply the start contract: {err}"))?
}

#[tauri::command]
pub async fn preview_bundle(
    state: State<'_, AppState>,
    json: String,
) -> Result<Vec<BundleEntry>, String> {
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    let entries = tauri::async_runtime::spawn_blocking(move || {
        crate::bundle::preview(&db_path, &app_data, &json)
    })
    .await
    .map_err(|err| format!("Failed to read the bundle: {err}"))??;
    log_bundle_messages(&entries);
    Ok(entries)
}

#[tauri::command]
pub async fn import_bundle(
    state: State<'_, AppState>,
    json: String,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<Vec<BundleEntry>, String> {
    authorize("import_bundle", origin, confirmed)?;
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        crate::bundle::import(&db_path, &app_data, &json)
    })
    .await
    .map_err(|err| format!("Failed to import the bundle: {err}"))?;
    match &result {
        Ok(entries) => log_bundle_messages(entries),
        Err(err) => log::warn!(target: "import", "bundle import failed: {err}"),
    }
    result
}

fn log_bundle_messages(entries: &[BundleEntry]) {
    for entry in entries {
        if let Some(message) = &entry.message {
            log::info!(target: "import", "bundle {}: {}", entry.id, message);
        }
    }
}

#[tauri::command]
pub async fn export_bundle(
    app: AppHandle,
    state: State<'_, AppState>,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<Option<String>, String> {
    authorize("export_bundle", origin, confirmed)?;
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    let json =
        tauri::async_runtime::spawn_blocking(move || crate::bundle::export(&db_path, &app_data))
            .await
            .map_err(|err| format!("Failed to build the bundle: {err}"))??;

    let chosen = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_file_name("easyai.json")
            .add_filter("JSON", &["json"])
            .blocking_save_file()
    })
    .await
    .map_err(|err| format!("Failed to open the save dialog: {err}"))?;
    let Some(file) = chosen else {
        return Ok(None);
    };
    let path = file
        .into_path()
        .map_err(|err| format!("Failed to resolve the export path: {err}"))?;
    std::fs::write(&path, json)
        .map_err(|err| format!("Failed to write {}: {err}", path.display()))?;
    Ok(Some(path.display().to_string()))
}

#[tauri::command]
pub async fn open_url(
    state: State<'_, AppState>,
    app_id: String,
    url: String,
) -> Result<(), String> {
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let recipe = catalog::find(&app_data, &app_id)?.recipe;
        let record = db::get_installed(&db_path, &app_id).ok().flatten();
        let usage = record
            .as_ref()
            .and_then(|record| lifecycle::method_for(&recipe, record))
            .and_then(|method| recipe.effective_usage(method))
            .or_else(|| recipe.usage.clone())
            .ok_or_else(|| "This application declares no usage URLs.".to_string())?;
        if !usage.declares(&url) {
            return Err("This URL is not declared by the application's recipe.".to_string());
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("Only http and https URLs can be opened.".to_string());
        }
        open_external(&url)
    })
    .await
    .map_err(|err| format!("Failed to open the URL: {err}"))?
}

#[tauri::command]
pub async fn open_local_url(url: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let parsed = reqwest::Url::parse(&url).map_err(|_| "Enter a valid URL.".to_string())?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("Only http and https URLs can be opened.".to_string());
        }
        if !matches!(
            parsed.host_str(),
            Some("localhost") | Some("127.0.0.1") | Some("::1")
        ) {
            return Err("Only local URLs can be opened here.".to_string());
        }
        open_external(&url)
    })
    .await
    .map_err(|err| format!("Failed to open the URL: {err}"))?
}

fn open_external(url: &str) -> Result<(), String> {
    let mut command = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(target_os = "windows") {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", ""]);
        command
    } else {
        Command::new("xdg-open")
    };
    command
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("Could not open the URL: {err}"))
}

#[tauri::command]
pub async fn usage_check(
    state: State<'_, AppState>,
    app_id: String,
) -> Result<UsageReport, String> {
    let db_path = state.db_path.clone();
    let app_data = state.app_data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (recipe, method, record) = installed_context(&db_path, &app_data, &app_id)?;
        let running = crate::methods::is_running(&method, &record, &app_data);
        Ok(usage::run_check(
            &db_path, &recipe, &method, &record, running,
        ))
    })
    .await
    .map_err(|err| format!("Failed to check usage: {err}"))?
}

#[tauri::command]
pub async fn get_usage_report(
    state: State<'_, AppState>,
    app_id: String,
) -> Result<UsageReport, String> {
    let db_path = state.db_path.clone();
    let app_data = state.app_data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (recipe, method, record) = installed_context(&db_path, &app_data, &app_id)?;
        Ok(usage::report(&db_path, &recipe, &method, &record))
    })
    .await
    .map_err(|err| format!("Failed to load the usage report: {err}"))?
}

#[tauri::command]
pub async fn discover_usage(
    state: State<'_, AppState>,
    app_id: String,
) -> Result<Vec<DetectedEntry>, String> {
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (recipe, method, record) = installed_context(&db_path, &app_data, &app_id)?;
        Ok(usage::discover(&app_data, &recipe, &method, &record))
    })
    .await
    .map_err(|err| format!("Failed to discover usage entry points: {err}"))?
}

#[tauri::command]
pub async fn reinfer_usage(
    state: State<'_, AppState>,
    app_id: String,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<(), String> {
    authorize("reinfer_usage", origin, confirmed)?;
    let app_data = state.app_data_dir.clone();
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        reinfer_usage_blocking(&db_path, &app_data, &app_id)
    })
    .await
    .map_err(|err| format!("Failed to re-analyze usage: {err}"))?
}

#[tauri::command]
pub async fn check_updates(
    state: State<'_, AppState>,
    app_id: String,
) -> Result<UpdateStatus, String> {
    let db_path = state.db_path.clone();
    let app_data = state.app_data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || update::check(&db_path, &app_data, &app_id))
        .await
        .map_err(|err| format!("Failed to check for updates: {err}"))?
}

#[tauri::command]
pub async fn check_all_updates(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<UpdateStatus>, String> {
    let db_path = state.db_path.clone();
    let app_data = state.app_data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || Ok(update::check_all(&app, &db_path, &app_data)))
        .await
        .map_err(|err| format!("Failed to check for updates: {err}"))?
}

#[tauri::command]
pub async fn get_update_status(
    state: State<'_, AppState>,
    app_id: String,
) -> Result<Option<UpdateStatus>, String> {
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || Ok(update::cached(&db_path, &app_id)))
        .await
        .map_err(|err| format!("Failed to load the update status: {err}"))?
}

fn reinfer_usage_blocking(db_path: &Path, app_data: &Path, app_id: &str) -> Result<(), String> {
    let entry = catalog::find(app_data, app_id)?;
    let source = entry
        .source
        .as_ref()
        .ok_or_else(|| "Only imported recipes can be re-analyzed.".to_string())?;
    let mut recipe = entry.recipe.clone();
    // The user's Re-analyze click authorizes running the installed command's
    // --help. Static archive inference stays the preferred source.
    let detected_cli = installed_context(db_path, app_data, app_id)
        .map(|(installed, method, record)| usage::detect_cli_usage(&installed, &method, &record))
        .unwrap_or_default();
    let (owner, repo_name) = infer_repo_parts(&recipe, &source.url)
        .ok_or_else(|| "Could not determine the GitHub repository for this recipe.".to_string())?;
    let repo = crate::github::repo_summary(&owner, &repo_name)?;
    let release = crate::github::latest_release(&owner, &repo_name)?
        .ok_or_else(|| "The repository has no release to inspect.".to_string())?;
    let platform = probe::current_platform_id()?;
    let inference = usage_infer::infer_release(
        &owner,
        &repo_name,
        repo.description.as_deref(),
        &release,
        &platform,
        None,
    );
    let archive_has_usage =
        inference.category.is_some() || inference.launch.is_some() || !inference.cli.is_empty();
    if !archive_has_usage && detected_cli.is_empty() {
        return Err(if inference.warnings.is_empty() {
            "No usage could be inferred from the release archive or the installed command's --help output.".to_string()
        } else {
            inference.warnings.join(" ")
        });
    }
    if inference.category.is_some() {
        recipe.category = inference.category;
    }
    let usage = recipe.usage.get_or_insert_with(Default::default);
    if usage.website.is_none() {
        usage.website = repo.homepage.clone();
    }
    if let Some(launch) = inference.launch {
        usage.launch = Some(launch);
    }
    if !inference.cli.is_empty() {
        usage.cli = inference.cli;
    } else if !detected_cli.is_empty() {
        usage.cli = detected_cli;
    }
    usage.inferred = true;
    usage.source = Some(if archive_has_usage {
        inference.source.clone()
    } else {
        "installed-help".to_string()
    });
    usage.confidence = Some(if archive_has_usage {
        inference.confidence.clone()
    } else {
        "medium".to_string()
    });
    catalog::update_imported_recipe(app_data, &recipe)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::reinfer_usage_blocking;

    #[test]
    fn reanalyze_rejects_bundled_recipes() {
        let directory = std::env::temp_dir().join(format!(
            "easyai-reinfer-bundled-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let err = reinfer_usage_blocking(&directory, &directory, "ollama").unwrap_err();
        assert!(err.contains("Only imported"), "{err}");
        std::fs::remove_dir_all(&directory).unwrap();
    }
}

fn infer_repo_parts(recipe: &catalog::Recipe, source_url: &str) -> Option<(String, String)> {
    if let Some(parts) = catalog::parse_github_repo_url(source_url) {
        return Some(parts);
    }
    recipe.methods.iter().find_map(|method| {
        method
            .source
            .as_ref()?
            .repo
            .as_ref()?
            .split_once('/')
            .map(|(owner, repo)| (owner.to_string(), repo.to_string()))
    })
}

#[tauri::command]
pub async fn get_method_settings(state: State<'_, AppState>) -> Result<MethodSettings, String> {
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || Ok(load_method_settings(&db_path)))
        .await
        .map_err(|err| format!("Failed to load method settings: {err}"))?
}

#[tauri::command]
pub async fn save_method_settings(
    state: State<'_, AppState>,
    settings: MethodSettings,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<(), String> {
    authorize("save_method_settings", origin, confirmed)?;
    let mut seen = std::collections::HashSet::new();
    if settings.order.len() != TIERS.len()
        || settings
            .order
            .iter()
            .any(|tier| !TIERS.contains(&tier.as_str()))
        || !settings.order.iter().all(|tier| seen.insert(tier.clone()))
    {
        return Err("The tier order must contain T0, T1, T2, T3, and T4 exactly once.".to_string());
    }
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let value = serde_json::to_string(&settings)
            .map_err(|err| format!("Failed to serialize method settings: {err}"))?;
        db::set_setting(&db_path, "method_tiers", &value)
            .map_err(|err| format!("Failed to save method settings: {err}"))
    })
    .await
    .map_err(|err| format!("Failed to save method settings: {err}"))?
}

/// The install location as it stands right now.
///
/// `defaultRoot` is what `<app_data>/apps` resolves to, so the UI can show the
/// fallback without duplicating the path logic. `configured` is the raw setting
/// (empty when unset) and `root` is the effective directory.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallRootInfo {
    pub root: String,
    pub default_root: String,
    pub configured: String,
    pub restart_required: bool,
}

fn install_root_info(state: &AppState) -> InstallRootInfo {
    let default_root = probe::apps_dir(&state.app_data_dir, None);
    let configured = db::get_setting(&state.db_path, crate::INSTALL_ROOT_KEY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let desired = crate::resolve_install_root(&state.db_path).unwrap_or(None);
    InstallRootInfo {
        root: state
            .install_root
            .clone()
            .unwrap_or_else(|| default_root.clone())
            .to_string_lossy()
            .to_string(),
        default_root: default_root.to_string_lossy().to_string(),
        configured,
        // The path is read once at startup, so a saved change only takes
        // effect on the next launch.
        restart_required: desired != state.install_root,
    }
}

#[tauri::command]
pub async fn get_install_root(state: State<'_, AppState>) -> Result<InstallRootInfo, String> {
    Ok(install_root_info(&state))
}

#[tauri::command]
pub async fn save_install_root(
    state: State<'_, AppState>,
    path: String,
    origin: Option<String>,
    confirmed: Option<bool>,
) -> Result<InstallRootInfo, String> {
    authorize("save_install_root", origin, confirmed)?;
    let trimmed = path.trim().to_string();
    if !trimmed.is_empty() {
        let candidate = std::path::PathBuf::from(&trimmed);
        if !candidate.is_absolute() {
            return Err("The install root must be an absolute path.".to_string());
        }
        // Creating it up front turns a typo or a permission problem into an
        // immediate error instead of a failed install later on.
        std::fs::create_dir_all(&candidate)
            .map_err(|err| format!("Failed to create {}: {err}", candidate.display()))?;
    }
    let db_path = state.db_path.clone();
    let stored = trimmed.clone();
    tauri::async_runtime::spawn_blocking(move || {
        db::set_setting(&db_path, crate::INSTALL_ROOT_KEY, &stored)
            .map_err(|err| format!("Failed to save the install root: {err}"))
    })
    .await
    .map_err(|err| format!("Failed to save the install root: {err}"))??;
    Ok(install_root_info(&state))
}

#[tauri::command]
pub async fn get_bom(
    state: State<'_, AppState>,
    app_id: String,
) -> Result<crate::methods::Bom, String> {
    let app_data = state.app_data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || crate::methods::read_bom(&app_data, &app_id))
        .await
        .map_err(|err| format!("Failed to read the bill of materials: {err}"))?
}

#[tauri::command]
pub fn list_tools() -> Vec<ToolSpec> {
    tools::TOOLS.to_vec()
}

/// Sweep the local /24. Credentials are optional: without them only banners
/// and open ports are reported.
#[tauri::command]
pub async fn scan_lan(credentials: Option<SshCredentials>) -> Result<LanScanResult, String> {
    tauri::async_runtime::spawn_blocking(move || lanscan::scan(credentials))
        .await
        .map_err(|err| format!("The network scan failed: {err}"))?
}
