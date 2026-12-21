use crate::types::*;
use chrono::Utc;
use std::path::PathBuf;
use uuid::Uuid;

/// Manages the state of a single composition session, encapsulating its chat
/// transcript, active buffer, file association, and pattern undo/redo stack.
pub struct Session {
    pub id: String,
    pub messages: Vec<ChatMessage>,
    pub current_pattern: Option<String>,
    pub tempo: f64,
    pub playback: PlaybackState,
    /// Path of the file currently backing this session, if any.
    pub file_path: Option<PathBuf>,
    /// Code content as it was last written to / read from disk.
    /// Used to detect unsaved changes (dirty state).
    pub last_saved_snapshot: Option<String>,
    /// Encapsulated undo/redo pattern stack and cursor.
    history: Vec<String>,
    history_index: Option<usize>,
}

const MAX_HISTORY: usize = 256;

impl Session {
    pub fn new(default_tempo: f64) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            messages: Vec::new(),
            current_pattern: None,
            tempo: default_tempo,
            playback: PlaybackState::Stopped,
            file_path: None,
            last_saved_snapshot: None,
            history: Vec::new(),
            history_index: None,
        }
    }

    /// Record that the session's working code was persisted to `path`.
    pub fn mark_saved(&mut self, path: PathBuf, code: String) {
        self.file_path = Some(path);
        self.last_saved_snapshot = Some(code.clone());
        self.current_pattern = Some(code);
    }

    /// Load external code into the session as the current buffer.
    /// `path` is set when the code comes from a file (so Save reuses it).
    /// Resets the undo/redo stack and seeds `code` as the initial baseline so
    /// undo cannot restore a previous file's pattern.
    pub fn load_code(&mut self, code: String, path: Option<PathBuf>) {
        self.file_path = path;
        self.last_saved_snapshot = Some(code.clone());
        self.history.clear();
        self.history_index = None;
        self.record_baseline(&code);
    }

    /// Reset to a blank in-memory buffer with no backing file.
    pub fn new_file(&mut self) {
        self.file_path = None;
        self.last_saved_snapshot = None;
        self.current_pattern = None;
        self.history.clear();
        self.history_index = None;
    }

    /// Record the current editor text on the undo stack if it differs from the
    /// active history entry, truncating any forward redo branch.
    pub fn record_baseline(&mut self, code: &str) {
        let matches_active = self
            .history_index
            .and_then(|i| self.history.get(i))
            .map(String::as_str)
            == Some(code);
        if !matches_active {
            if let Some(idx) = self.history_index {
                self.history.truncate(idx + 1);
            } else {
                self.history.clear();
            }
            self.history.push(code.to_string());
            if self.history.len() > MAX_HISTORY {
                let excess = self.history.len() - MAX_HISTORY;
                self.history.drain(..excess);
            }
            self.history_index = Some(self.history.len() - 1);
        }
        self.current_pattern = Some(code.to_string());
    }

    pub fn add_user_message(&mut self, content: String) -> &ChatMessage {
        self.messages.push(ChatMessage {
            id: Uuid::new_v4().to_string(),
            role: ChatRole::User,
            content,
            timestamp: Utc::now(),
            tools: Vec::new(),
        });
        self.messages.last().unwrap()
    }

    pub fn add_assistant_message(&mut self, content: String) -> &ChatMessage {
        self.add_assistant_message_with_tools(content, Vec::new())
    }

    /// A line shown in the transcript but never sent to the model, such as
    /// "the reply was cut off".
    pub fn add_system_message(&mut self, content: String) -> &ChatMessage {
        self.messages.push(ChatMessage {
            id: Uuid::new_v4().to_string(),
            role: ChatRole::System,
            content,
            timestamp: Utc::now(),
            tools: Vec::new(),
        });
        self.messages.last().unwrap()
    }

    /// Record an assistant turn together with the compact [`ToolTrace`]s it
    /// produced, so the tool exchange survives into later turns' context instead
    /// of collapsing to text-only.
    pub fn add_assistant_message_with_tools(
        &mut self,
        content: String,
        tools: Vec<ToolTrace>,
    ) -> &ChatMessage {
        self.messages.push(ChatMessage {
            id: Uuid::new_v4().to_string(),
            role: ChatRole::Assistant,
            content,
            timestamp: Utc::now(),
            tools,
        });
        self.messages.last().unwrap()
    }

    pub fn set_pattern(&mut self, code: String) {
        if let Some(idx) = self.history_index {
            self.history.truncate(idx + 1);
        } else {
            self.history.clear();
        }
        self.history.push(code.clone());
        if self.history.len() > MAX_HISTORY {
            let excess = self.history.len() - MAX_HISTORY;
            self.history.drain(..excess);
        }
        self.history_index = Some(self.history.len() - 1);
        self.current_pattern = Some(code);
    }

    /// Undo to previous pattern. Returns the pattern code if available.
    pub fn undo(&mut self) -> Option<&str> {
        let idx = self.history_index?;
        if idx == 0 {
            return None;
        }
        self.history_index = Some(idx - 1);
        let code = &self.history[idx - 1];
        self.current_pattern = Some(code.clone());
        Some(code)
    }

    /// Redo to next pattern. Returns the pattern code if available.
    pub fn redo(&mut self) -> Option<&str> {
        let idx = self.history_index?;
        if idx + 1 >= self.history.len() {
            return None;
        }
        self.history_index = Some(idx + 1);
        let code = &self.history[idx + 1];
        self.current_pattern = Some(code.clone());
        Some(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_redo_and_branch_truncation() {
        let mut s = Session::new(120.0);
        assert!(s.undo().is_none());
        assert!(s.redo().is_none());

        s.set_pattern("s(\"bd\")".into());
        s.set_pattern("s(\"bd sd\")".into());
        s.set_pattern("s(\"bd sd hh\")".into());

        assert_eq!(s.undo(), Some("s(\"bd sd\")"));
        assert_eq!(s.current_pattern.as_deref(), Some("s(\"bd sd\")"));
        assert_eq!(s.undo(), Some("s(\"bd\")"));
        assert!(s.undo().is_none());

        assert_eq!(s.redo(), Some("s(\"bd sd\")"));

        // Pushing a new pattern after undo drops the forward redo branch.
        s.set_pattern("s(\"cp\")".into());
        assert!(s.redo().is_none());
        assert_eq!(s.undo(), Some("s(\"bd sd\")"));

        s.new_file();
        assert!(s.current_pattern.is_none());
        assert!(s.undo().is_none());
    }

    #[test]
    fn record_baseline_preserves_empty_and_manual_edits() {
        let mut s = Session::new(120.0);
        // Empty initial buffer before first AI edit.
        s.record_baseline("");
        s.set_pattern("s(\"bd*4\")".into());
        assert_eq!(s.undo(), Some(""));
        assert!(s.undo().is_none());
        assert_eq!(s.redo(), Some("s(\"bd*4\")"));

        // Duplicate record_baseline is a no-op on history.
        s.record_baseline("s(\"bd*4\")");
        assert_eq!(s.undo(), Some(""));
        assert_eq!(s.redo(), Some("s(\"bd*4\")"));

        // Manual edit U1 between AI edits A1 and A2: Undo after A2 restores U1.
        s.record_baseline("s(\"bd*4, hh*8\")");
        s.set_pattern("s(\"bd*4, hh*8, cp*2\")".into());
        assert_eq!(s.undo(), Some("s(\"bd*4, hh*8\")"));
        assert_eq!(s.undo(), Some("s(\"bd*4\")"));
        assert_eq!(s.undo(), Some(""));
    }

    #[test]
    fn load_code_resets_history_across_file_switches() {
        let mut s = Session::new(120.0);
        s.load_code("s(\"bd\")".into(), Some(PathBuf::from("one.strudel")));
        s.set_pattern("s(\"bd sd\")".into());
        assert_eq!(s.current_pattern.as_deref(), Some("s(\"bd sd\")"));

        // Switching to a second file drops the first file's undo stack.
        s.load_code("note(\"c3\")".into(), Some(PathBuf::from("two.strudel")));
        assert!(s.undo().is_none());
        assert!(s.redo().is_none());
        assert_eq!(s.current_pattern.as_deref(), Some("note(\"c3\")"));

        // Subsequent AI edit on the newly loaded file undoes back to its loaded text.
        s.record_baseline("note(\"c3\")");
        s.set_pattern("note(\"c3 e3\")".into());
        assert_eq!(s.undo(), Some("note(\"c3\")"));
        assert!(s.undo().is_none());
    }
}
