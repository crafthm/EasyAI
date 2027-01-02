use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;

use crate::events::EventSink;
use crate::{db, logging};

/// Wraps a Tauri handle as an [`EventSink`] so desktop commands can keep
/// passing `&AppHandle` where the engine expects a sink.
#[cfg(feature = "desktop")]
pub fn tauri_sink(app: &tauri::AppHandle) -> Arc<dyn EventSink> {
    Arc::new(app.clone())
}

fn emit_event(sink: &dyn EventSink, event: &str, payload: impl Serialize) {
    sink.emit(event, serde_json::to_value(payload).unwrap_or(Value::Null));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Installing,
    Starting,
    Stopping,
    Uninstalling,
}

impl Phase {
    pub fn state(self) -> &'static str {
        match self {
            Phase::Installing => "installing",
            Phase::Starting => "starting",
            Phase::Stopping => "stopping",
            Phase::Uninstalling => "uninstalling",
        }
    }
}

pub struct JobManager {
    active: Mutex<HashMap<String, Phase>>,
}

impl Default for JobManager {
    fn default() -> Self {
        Self::new()
    }
}

impl JobManager {
    pub fn new() -> Self {
        Self {
            active: Mutex::new(HashMap::new()),
        }
    }

    pub fn try_begin(self: &Arc<Self>, app_id: &str, phase: Phase) -> Result<JobGuard, String> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| "Job state is unavailable.".to_string())?;
        if let Some(existing) = active.get(app_id) {
            return Err(format!(
                "'{app_id}' is already busy ({}). Wait for the current operation to finish.",
                existing.state()
            ));
        }
        active.insert(app_id.to_string(), phase);
        Ok(JobGuard {
            manager: Arc::clone(self),
            app_id: app_id.to_string(),
        })
    }

    pub fn phase(&self, app_id: &str) -> Option<Phase> {
        self.active
            .lock()
            .ok()
            .and_then(|active| active.get(app_id).copied())
    }

    pub fn is_active(&self, app_id: &str) -> bool {
        self.phase(app_id).is_some()
    }
}

pub struct JobGuard {
    manager: Arc<JobManager>,
    app_id: String,
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.manager.active.lock() {
            active.remove(&self.app_id);
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStateEvent {
    pub app_id: String,
    pub state: String,
    pub version: Option<String>,
    pub managed: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobLogEvent {
    pub job_id: i64,
    pub app_id: String,
    pub line: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobFinishedEvent {
    pub job_id: i64,
    pub app_id: String,
    pub state: String,
    pub error: Option<String>,
}

pub(crate) fn progress_percent(bytes: Option<u64>, total_bytes: Option<u64>) -> Option<u8> {
    match (bytes, total_bytes) {
        (Some(bytes), Some(total)) if total > 0 => {
            Some(((bytes.saturating_mul(100) / total).min(100)) as u8)
        }
        _ => None,
    }
}

/// Coarse progress of a running job, emitted as the job moves through its
/// stages and, while downloading, as the byte count advances.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobProgressEvent {
    pub job_id: i64,
    pub app_id: String,
    /// Short human-readable label for the current stage, e.g. "Downloading",
    /// "Extracting", "Installing".
    pub stage: String,
    /// Human-readable detail line, e.g. "36.5 MB of 70.2 MB (52%)".
    pub detail: String,
    /// Percentage 0-100 once the stage knows its total size.
    pub percent: Option<u8>,
    pub bytes: Option<u64>,
    pub total_bytes: Option<u64>,
}

/// Percentage progress for a fetch operation (e.g. previewing/importing a
/// recipe). `percent` is `None` until a download knows its total size.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchProgressEvent {
    pub percent: Option<u8>,
}

pub fn emit_fetch_progress(sink: Option<&dyn EventSink>, percent: Option<u8>) {
    if let Some(sink) = sink {
        emit_event(sink, "fetch-progress", FetchProgressEvent { percent });
    }
}

pub fn emit_state(
    sink: &dyn EventSink,
    app_id: &str,
    state: &str,
    version: Option<&str>,
    managed: bool,
) {
    emit_event(
        sink,
        "app-state-changed",
        AppStateEvent {
            app_id: app_id.to_string(),
            state: state.to_string(),
            version: version.map(str::to_string),
            managed,
        },
    );
}

struct LogFile {
    file: File,
}

impl LogFile {
    fn create(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("Failed to create log directory: {err}"))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|err| format!("Failed to open log file {}: {err}", path.display()))?;
        Ok(Self { file })
    }

    fn write_line(&mut self, line: &str) -> Result<(), String> {
        writeln!(self.file, "{line}").map_err(|err| format!("Failed to write log: {err}"))?;
        self.file
            .flush()
            .map_err(|err| format!("Failed to flush log: {err}"))
    }
}

pub struct JobLogger {
    pub job_id: i64,
    pub app_id: String,
    db_path: PathBuf,
    sink: Arc<dyn EventSink>,
    file: LogFile,
    started: Instant,
}

impl JobLogger {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        sink: Arc<dyn EventSink>,
        db_path: &Path,
        logs_dir: &Path,
        app_id: &str,
        kind: &str,
        origin: &str,
        method_id: Option<&str>,
        plan_json: Option<&str>,
    ) -> Result<Self, String> {
        std::fs::create_dir_all(logs_dir)
            .map_err(|err| format!("Failed to create log directory: {err}"))?;

        let job_id = db::create_job(db_path, app_id, kind, origin, "", method_id, plan_json)
            .map_err(|err| format!("Failed to record job: {err}"))?;
        let log_path = logs_dir.join(format!("{job_id}.log"));
        db::set_job_log_path(db_path, job_id, &log_path.to_string_lossy())
            .map_err(|err| format!("Failed to record job log path: {err}"))?;

        let mut logger = Self {
            job_id,
            app_id: app_id.to_string(),
            db_path: db_path.to_path_buf(),
            sink,
            file: LogFile::create(&log_path)?,
            started: Instant::now(),
        };
        logger.log(format!(
            "[{kind}] started (origin: {origin}, method: {})",
            method_id.unwrap_or("-")
        ));
        Ok(logger)
    }

    pub fn log(&mut self, line: impl AsRef<str>) {
        let line = format!(
            "[{}] {}",
            logging::timestamp(),
            logging::redact(line.as_ref())
        );
        if let Err(err) = self.file.write_line(&line) {
            let _ = self
                .file
                .write_line(&format!("(failed to write log: {err})"));
        }
        emit_event(
            self.sink.as_ref(),
            "job-log",
            JobLogEvent {
                job_id: self.job_id,
                app_id: self.app_id.clone(),
                line,
            },
        );
    }

    pub fn progress(
        &self,
        stage: impl Into<String>,
        detail: impl Into<String>,
        bytes: Option<u64>,
        total_bytes: Option<u64>,
    ) {
        let percent = progress_percent(bytes, total_bytes);
        emit_event(
            self.sink.as_ref(),
            "job-progress",
            JobProgressEvent {
                job_id: self.job_id,
                app_id: self.app_id.clone(),
                stage: stage.into(),
                detail: detail.into(),
                percent,
                bytes,
                total_bytes,
            },
        );
    }

    pub fn finish(mut self, result: Result<(), String>) -> Result<(), String> {
        let elapsed = self.started.elapsed().as_secs_f64();
        let (state, error) = match &result {
            Ok(()) => ("succeeded", None),
            Err(err) => ("failed", Some(logging::redact(err))),
        };
        match &error {
            Some(err) => self.log(format!("FAILED after {elapsed:.1}s: {err}")),
            None => self.log(format!("Finished in {elapsed:.1}s.")),
        }

        db::finish_job(&self.db_path, self.job_id, state, error.as_deref())
            .map_err(|err| format!("Failed to record job result: {err}"))?;
        emit_event(
            self.sink.as_ref(),
            "job-finished",
            JobFinishedEvent {
                job_id: self.job_id,
                app_id: self.app_id.clone(),
                state: state.to_string(),
                error,
            },
        );

        result
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::sync::Arc;

    use super::{progress_percent, JobManager, LogFile, Phase};

    #[test]
    fn progress_percent_is_bounded_and_requires_a_total() {
        assert_eq!(progress_percent(Some(50), Some(100)), Some(50));
        assert_eq!(progress_percent(Some(200), Some(100)), Some(100));
        assert_eq!(progress_percent(Some(10), Some(0)), None);
        assert_eq!(progress_percent(Some(10), None), None);
        assert_eq!(progress_percent(None, Some(100)), None);
    }

    #[test]
    fn rejects_second_job_for_same_app() {
        let manager = Arc::new(JobManager::new());
        let _first = manager.try_begin("ollama", Phase::Installing).unwrap();
        let err = match manager.try_begin("ollama", Phase::Starting) {
            Ok(_) => panic!("expected the second job to be rejected"),
            Err(err) => err,
        };
        assert!(err.contains("already busy"), "{err}");
    }

    #[test]
    fn accepts_jobs_for_different_apps() {
        let manager = Arc::new(JobManager::new());
        let _first = manager.try_begin("ollama", Phase::Installing).unwrap();
        let _second = manager.try_begin("other", Phase::Installing).unwrap();
        assert!(manager.is_active("ollama"));
        assert!(manager.is_active("other"));
    }

    #[test]
    fn guard_releases_app_when_dropped() {
        let manager = Arc::new(JobManager::new());
        {
            let _guard = manager.try_begin("ollama", Phase::Stopping).unwrap();
            assert!(manager.is_active("ollama"));
        }
        assert!(!manager.is_active("ollama"));
    }

    #[test]
    fn log_file_persists_lines() {
        let path =
            std::env::temp_dir().join(format!("easyai-job-log-test-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let mut log = LogFile::create(&path).unwrap();
            log.write_line("first").unwrap();
            log.write_line("second").unwrap();
        }
        let mut contents = String::new();
        std::fs::File::open(&path)
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "first\nsecond\n");
        std::fs::remove_file(&path).unwrap();
    }
}
