//! Session autosave + restore. Persists chat history, BPM, and the file
//! path last opened so the app can resume where the user left off.
//!
//! Writes to `{app_data_dir}/session.json` via atomic temp-file rename.
//! Autosave is throttled to at most once every `AUTOSAVE_MIN_INTERVAL`.

use crate::state::AppState;
use cycletron_core::types::ChatMessage;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tauri::State;

const AUTOSAVE_MIN_INTERVAL: Duration = Duration::from_secs(2);
pub const SESSION_SCHEMA_VERSION: u32 = 1;

fn default_session_schema_version() -> u32 {
    SESSION_SCHEMA_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    #[serde(default = "default_session_schema_version")]
    pub schema_version: u32,
    pub file_path: Option<PathBuf>,
    pub code: String,
    pub bpm: f64,
    pub messages: Vec<ChatMessage>,
    pub saved_at: chrono::DateTime<chrono::Utc>,
    #[serde(default)]
    pub show_path: Option<String>,
    #[serde(default)]
    pub show_text: Option<String>,
    #[serde(default)]
    pub show_dirty: bool,
}

fn snapshot_path(dir: &Path) -> PathBuf {
    dir.join("session.json")
}

fn write_snapshot(dir: &Path, snap: &SessionSnapshot) -> std::io::Result<()> {
    crate::fs_util::write_json_atomic(&snapshot_path(dir), snap)
}

pub(crate) fn load_snapshot(dir: &Path) -> Option<SessionSnapshot> {
    crate::fs_util::read_json(&snapshot_path(dir))
}

/// Persist a snapshot of the current session. Throttled — callers can
/// safely invoke this on every editor change.
#[tauri::command]
pub fn autosave_session(
    code: String,
    bpm: f64,
    show_path: Option<String>,
    show_text: Option<String>,
    show_dirty: Option<bool>,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    *state.active_show_path.lock() = show_path
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let now = Instant::now();
    {
        let mut last = state.last_autosave.lock();
        if let Some(prev) = *last
            && now.duration_since(prev) < AUTOSAVE_MIN_INTERVAL
        {
            return Ok(false);
        }
        *last = Some(now);
    }

    let dir = state
        .app_data_dir()
        .ok_or_else(|| "app data dir not initialized".to_string())?;

    let (file_path, messages) = {
        let session = state.session.lock();
        (session.file_path.clone(), session.messages.clone())
    };

    let snap = SessionSnapshot {
        schema_version: SESSION_SCHEMA_VERSION,
        file_path,
        code,
        bpm,
        messages,
        saved_at: chrono::Utc::now(),
        show_path,
        show_text,
        show_dirty: show_dirty.unwrap_or(false),
    };

    write_snapshot(&dir, &snap).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Load the last-saved snapshot, if any. Also restores chat messages into
/// the in-memory session so subsequent AI calls have context.
#[tauri::command]
pub fn restore_session(state: State<'_, AppState>) -> Option<SessionSnapshot> {
    let dir = state.app_data_dir()?;
    let mut snap = load_snapshot(&dir)?;

    {
        let mut session = state.session.lock();
        session.messages = snap.messages.clone();
        session.tempo = snap.bpm;
        // The file on disk is what was saved; the snapshot may hold unsaved
        // edits on top. A file that's gone is dropped, so Save asks where.
        let saved = snap
            .file_path
            .as_deref()
            .and_then(|p| crate::files::read_file(p).ok());
        match saved {
            Some(doc) => {
                state.authorize_read(&doc.path);
                session.file_path = Some(doc.path);
                session.last_saved_snapshot = Some(doc.code);
            }
            None => snap.file_path = None,
        }
        session.record_baseline(&snap.code);
        if snap.code.trim().is_empty() {
            session.current_pattern = None;
        }
    }
    let active_show = snap
        .show_path
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if let Some(ref show_pb) = active_show {
        state.authorize_read(show_pb);
    }
    *state.active_show_path.lock() = active_show;

    Some(snap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_roundtrips() {
        let dir = std::env::temp_dir().join("cycletron_persist_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let snap = SessionSnapshot {
            schema_version: SESSION_SCHEMA_VERSION,
            file_path: Some(PathBuf::from("/tmp/foo.strudel")),
            code: "s(\"bd\")".to_string(),
            bpm: 123.0,
            messages: vec![],
            saved_at: chrono::Utc::now(),
            show_path: Some("/tmp/set.show.toml".to_string()),
            show_text: Some("[show]\ntitle = \"Live\"\n".to_string()),
            show_dirty: true,
        };
        write_snapshot(&dir, &snap).unwrap();
        let back = load_snapshot(&dir).unwrap();
        assert_eq!(back.schema_version, SESSION_SCHEMA_VERSION);
        assert_eq!(back.bpm, 123.0);
        assert_eq!(back.code, "s(\"bd\")");
        assert_eq!(
            back.file_path.unwrap().to_string_lossy(),
            "/tmp/foo.strudel"
        );
        assert_eq!(back.show_path.as_deref(), Some("/tmp/set.show.toml"));
        assert_eq!(
            back.show_text.as_deref(),
            Some("[show]\ntitle = \"Live\"\n")
        );
        assert!(back.show_dirty);

        // Legacy snapshots without show_* fields still deserialize with defaults.
        let legacy = serde_json::json!({
            "schema_version": 1,
            "file_path": null,
            "code": "",
            "bpm": 120.0,
            "messages": [],
            "saved_at": "2026-01-01T00:00:00Z"
        });
        let legacy_back: SessionSnapshot = serde_json::from_value(legacy).unwrap();
        assert!(legacy_back.show_path.is_none());
        assert!(legacy_back.show_text.is_none());
        assert!(!legacy_back.show_dirty);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_keeps_tool_envelopes_and_reads_legacy_traces() {
        use cycletron_core::types::{ChatRole, ToolCategory, ToolOutcome, ToolTrace};
        let dir = std::env::temp_dir().join("cycletron_persist_tools_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let snap = SessionSnapshot {
            schema_version: SESSION_SCHEMA_VERSION,
            file_path: None,
            code: String::new(),
            bpm: 120.0,
            messages: vec![ChatMessage {
                id: "m1".into(),
                role: ChatRole::Assistant,
                content: "tried".into(),
                timestamp: chrono::Utc::now(),
                tools: vec![ToolTrace {
                    id: "c1".into(),
                    name: "validate_pattern".into(),
                    input: serde_json::json!({ "code": "s(\"bd\")" }),
                    outcome: ToolOutcome::failed(ToolCategory::InvalidCode, "INVALID: x"),
                    duration_ms: 7,
                }],
            }],
            saved_at: chrono::Utc::now(),
            show_path: None,
            show_text: None,
            show_dirty: false,
        };
        write_snapshot(&dir, &snap).unwrap();
        let back = load_snapshot(&dir).unwrap();
        let t = &back.messages[0].tools[0];
        assert_eq!(t.outcome.category, Some(ToolCategory::InvalidCode));
        assert_eq!(t.outcome.text, "INVALID: x");
        assert_eq!(t.duration_ms, 7);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
