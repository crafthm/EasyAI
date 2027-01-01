use serde_json::Value;

/// Where engine progress and state events go.
///
/// The desktop app forwards events to the window through Tauri
/// (`tauri::AppHandle` implements this trait); authoring tools such as the
/// smoke harness collect them in memory. The engine itself never depends on a
/// UI.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: &str, payload: Value);
}

/// Sink for callers that do not care about events (tests, headless tools).
pub struct NoopSink;

impl EventSink for NoopSink {
    fn emit(&self, _event: &str, _payload: Value) {}
}

#[cfg(feature = "desktop")]
impl EventSink for tauri::AppHandle {
    fn emit(&self, event: &str, payload: Value) {
        let _ = tauri::Emitter::emit(self, event, payload);
    }
}
