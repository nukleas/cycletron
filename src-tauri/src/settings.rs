//! Authoritative user settings store (Preferences modal).
//!
//! Lives at `{app_data_dir}/settings.json`. Unset optional fields fall back to
//! their in-code defaults (for example [`DEFAULT_TEMPO`]).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

const SETTINGS_FILE: &str = "settings.json";
pub const SETTINGS_SCHEMA_VERSION: u32 = 1;

fn default_settings_schema_version() -> u32 {
    SETTINGS_SCHEMA_VERSION
}

/// Default session tempo in BPM when the user has not set an override.
pub const DEFAULT_TEMPO: f64 = 120.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserSettings {
    #[serde(default = "default_settings_schema_version")]
    pub schema_version: u32,
    /// Multi-provider LLM configuration (active provider + per-provider
    /// profiles). API keys are NOT stored here — they live in the OS keychain.
    #[serde(default)]
    pub llm: LlmSettings,
    /// Legacy single-provider Anthropic block. Kept only so the pre-multiprovider
    /// plaintext key/model can be migrated into `llm` + the keychain on first
    /// launch; new writes go through `llm` and the keychain. See
    /// [`UserSettings::migrate_legacy_anthropic`].
    #[serde(default)]
    pub anthropic: AnthropicOverrides,
    #[serde(default)]
    pub audio: AudioOverrides,
    #[serde(default)]
    pub updater: UpdaterSettings,
    #[serde(default)]
    pub notifications: NotificationSettings,
    #[serde(default)]
    pub metronome: MetronomeSettings,
    #[serde(default)]
    pub editor: EditorSettings,
    #[serde(default)]
    pub midi_input: MidiInputSettings,
    /// Which sample set live playback and export resolve sounds from.
    #[serde(default)]
    pub samples: SampleSetSettings,
    /// Repaint the UI from the desktop's own theme (Omarchy's `colors.toml`).
    /// Off by default: the neon palette is Cycletron's, and blending into the
    /// desktop should be something the user asks for.
    #[serde(default)]
    pub follow_desktop_theme: bool,
    /// First-run welcome modal has been dismissed. Defaults to false so a
    /// fresh install sees the onboarding flow.
    #[serde(default)]
    pub first_run_done: bool,
    /// App version the user last launched. Drives the What's New popup after
    /// an update; see [`UserSettings::take_whats_new`].
    #[serde(default)]
    pub last_seen_version: Option<String>,
    /// The user has explicitly turned the AI assistant on. Defaults to false:
    /// AI stays fully inert (no client built, no request sent) until the user
    /// opts in via the AI panel's consent dialog. See `build_agent_client`.
    #[serde(default)]
    pub ai_consent: bool,
}

/// Sample-set selection. One active set governs BOTH live playback and
/// export — they always consume the same manifests, so they cannot drift
/// apart. `active` is a set id from the `sample_sets` registry: the bundled
/// `"cycletron"` set (default), the built-in `"strudel"` set (strudio's
/// defaults, downloaded from upstream), or a user-defined set from
/// `{app_data}/sample-sets.json`. Non-bundled sets must be fully downloaded
/// before they can be activated (enforced by `set_user_settings`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleSetSettings {
    #[serde(default = "default_sample_set")]
    pub active: String,
}

impl Default for SampleSetSettings {
    fn default() -> Self {
        Self {
            active: default_sample_set(),
        }
    }
}

fn default_sample_set() -> String {
    "cycletron".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetronomeSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_metronome_volume")]
    pub volume: f32,
}

impl Default for MetronomeSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            volume: default_metronome_volume(),
        }
    }
}

fn default_metronome_volume() -> f32 {
    0.4
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MidiInputSettings {
    /// Selected input device id (native `midir` port index, as a string).
    /// `None` = listen on all inputs.
    #[serde(default)]
    pub device_id: Option<String>,
    /// MIDI CC number that drives master gain (default: 7).
    #[serde(default = "default_cc_gain")]
    pub cc_gain: u8,
    /// MIDI CC number that drives BPM (default: 74).
    #[serde(default = "default_cc_bpm")]
    pub cc_bpm: u8,
    /// Play notes through a separate GM-soundfont synth as the keyboard is
    /// played (live monitoring), independent of the strudel scheduler.
    #[serde(default)]
    pub monitor_enabled: bool,
    /// Bank name of the monitor instrument (e.g. `"gm_piano"`).
    #[serde(default = "default_monitor_instrument")]
    pub monitor_instrument: String,
    /// Monitor output gain (0.0 – 1.0).
    #[serde(default = "default_monitor_gain")]
    pub monitor_gain: f32,
    /// Pad/key → action bindings configured via "learn" mode.
    #[serde(default)]
    pub pad_assignments: Vec<PadAssignment>,
}

impl Default for MidiInputSettings {
    fn default() -> Self {
        Self {
            device_id: None,
            cc_gain: default_cc_gain(),
            cc_bpm: default_cc_bpm(),
            monitor_enabled: false,
            monitor_instrument: default_monitor_instrument(),
            monitor_gain: default_monitor_gain(),
            pad_assignments: Vec::new(),
        }
    }
}

/// A single pad/key → action binding. The `trigger` is the MIDI message that
/// fires the `action`; both are matched/dispatched on the frontend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PadAssignment {
    pub trigger: PadTrigger,
    /// Action id, e.g. `"togglePlay"`, `"stop"`, `"hush"`, `"evaluate"`,
    /// `"commit"`, `"clear"`, `"newTrack"`.
    pub action: String,
}

/// The MIDI message that triggers a pad action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PadTrigger {
    /// `"cc"` or `"note"`.
    pub kind: String,
    /// CC number or note number.
    pub value: u8,
}

fn default_cc_gain() -> u8 {
    7
}
fn default_cc_bpm() -> u8 {
    74
}
fn default_monitor_instrument() -> String {
    "sawtooth".to_string()
}
fn default_monitor_gain() -> f32 {
    0.8
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditorSettings {
    /// Autocomplete + hover docs in the code editor (sourced from the
    /// ground-truth DSL surface). Defaults to on.
    #[serde(default = "default_true")]
    pub assist_enabled: bool,
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            assist_enabled: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnthropicOverrides {
    /// API key. `None` means fall back to `ANTHROPIC_API_KEY` env var.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Model id. `None` means use the bundled default.
    #[serde(default)]
    pub model: Option<String>,
    /// Max tokens per response. `None` means use the bundled default.
    #[serde(default)]
    pub max_tokens: Option<u32>,
}

// ---------------------------------------------------------------------------
// Multi-provider LLM settings
// ---------------------------------------------------------------------------

/// LLM provider configuration: which provider is active, plus a per-provider
/// profile for each preset. API keys are never stored here — they live in the
/// OS keychain (see `secrets.rs`), keyed by provider id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmSettings {
    /// Active provider id: `"anthropic"`, `"grok"`, `"codex"`, `"openai"`,
    /// `"local"`, or `"custom"`.
    #[serde(default = "default_active_provider")]
    pub active: String,
    /// Per-provider profiles keyed by id. Missing entries fall back to the
    /// built-in preset defaults, so a partial map is fine.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderProfile>,
}

/// One provider's settings. The API key lives in the keychain, not here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderProfile {
    /// Wire codec: `"anthropic"` (Messages API) or `"openai"` (OpenAI-compatible
    /// chat completions — covers Grok, OpenAI, Ollama, LM Studio, …).
    pub codec: String,
    /// Base URL for OpenAI-compatible providers (e.g. `https://api.x.ai/v1`).
    /// `None`/empty for the Anthropic codec (endpoint is fixed).
    #[serde(default)]
    pub base_url: Option<String>,
    /// Model id.
    pub model: String,
    /// Max output tokens per response.
    pub max_tokens: u32,
}

fn default_active_provider() -> String {
    "anthropic".to_string()
}

impl Default for LlmSettings {
    fn default() -> Self {
        Self {
            active: default_active_provider(),
            providers: builtin_profiles(),
        }
    }
}

impl LlmSettings {
    /// Resolve the active provider's profile, filling in built-in defaults for
    /// any missing profile or unknown active id.
    pub fn active_profile(&self) -> ProviderProfile {
        self.providers
            .get(&self.active)
            .cloned()
            .or_else(|| builtin_profile(&self.active))
            .unwrap_or_else(|| builtin_profile("anthropic").expect("anthropic preset exists"))
    }
}

/// Built-in preset profile for a provider id, or `None` for an unknown id.
pub fn builtin_profile(id: &str) -> Option<ProviderProfile> {
    let p = |codec: &str, base: Option<&str>, model: &str, max_tokens: u32| ProviderProfile {
        codec: codec.to_string(),
        base_url: base.map(std::string::ToString::to_string),
        model: model.to_string(),
        max_tokens,
    };
    Some(match id {
        "anthropic" => p("anthropic", None, "claude-sonnet-4-6", 64000),
        "grok" => p("openai", Some("https://api.x.ai/v1"), "grok-4.5", 32000),
        // ChatGPT subscription via Codex OAuth → Responses backend.
        "codex" => p(
            "codex",
            Some("https://chatgpt.com/backend-api/codex"),
            "gpt-5.6-sol",
            32000,
        ),
        "openai" => p(
            "openai",
            Some("https://api.openai.com/v1"),
            "gpt-4.1",
            16000,
        ),
        "gemini" => p(
            "openai",
            Some("https://generativelanguage.googleapis.com/v1beta/openai"),
            "gemini-2.5-flash",
            32000,
        ),
        "openrouter" => p(
            "openai",
            Some("https://openrouter.ai/api/v1"),
            "anthropic/claude-sonnet-4",
            32000,
        ),
        "local" => p(
            "openai",
            Some("http://localhost:11434/v1"),
            "llama3.1",
            8192,
        ),
        "custom" => p("openai", None, "", 8192),
        _ => return None,
    })
}

fn builtin_profiles() -> BTreeMap<String, ProviderProfile> {
    [
        "anthropic",
        "grok",
        "codex",
        "openai",
        "gemini",
        "openrouter",
        "local",
        "custom",
    ]
    .into_iter()
    .filter_map(|id| builtin_profile(id).map(|p| (id.to_string(), p)))
    .collect()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioOverrides {
    /// Default tempo in BPM (`None` = use bundled default).
    #[serde(default)]
    pub default_tempo: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdaterSettings {
    /// Whether to check for updates automatically on startup. The actual
    /// endpoint(s) live in `tauri.conf.json` under `plugins.updater.endpoints`
    /// since the Tauri v2 updater plugin reads them at build time, not from
    /// user settings.
    #[serde(default = "default_true")]
    pub auto_check: bool,
}

fn default_true() -> bool {
    true
}

/// What's New after an update: show every release after `since`, up to
/// `current`, the running version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WhatsNew {
    pub since: Option<String>,
    pub current: String,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            llm: LlmSettings::default(),
            anthropic: AnthropicOverrides::default(),
            audio: AudioOverrides::default(),
            updater: UpdaterSettings::default(),
            notifications: NotificationSettings::default(),
            metronome: MetronomeSettings::default(),
            editor: EditorSettings::default(),
            midi_input: MidiInputSettings::default(),
            samples: SampleSetSettings::default(),
            follow_desktop_theme: false,
            first_run_done: false,
            last_seen_version: None,
            ai_consent: false,
        }
    }
}

impl UserSettings {
    pub fn load(app_data_dir: &Path) -> Self {
        let mut s: Self =
            crate::fs_util::read_json(&app_data_dir.join(SETTINGS_FILE)).unwrap_or_default();
        s.schema_version = SETTINGS_SCHEMA_VERSION;
        s
    }

    /// Record `current` as the last version seen, and say whether to show
    /// What's New. `None` when nothing changed, or on a fresh install (the
    /// welcome flow covers that). An existing user with no recorded version
    /// gets `since: None`: show only `current`'s notes.
    pub fn take_whats_new(&mut self, current: &str) -> Option<WhatsNew> {
        let previous = self.last_seen_version.replace(current.to_string());
        match previous {
            Some(prev) if prev == current => None,
            Some(prev) => Some(WhatsNew {
                since: Some(prev),
                current: current.to_string(),
            }),
            None if self.first_run_done => Some(WhatsNew {
                since: None,
                current: current.to_string(),
            }),
            None => None,
        }
    }

    pub fn save(&self, app_data_dir: &Path) -> std::io::Result<()> {
        let mut stamped = self.clone();
        stamped.schema_version = SETTINGS_SCHEMA_VERSION;
        crate::fs_util::write_json_atomic(&app_data_dir.join(SETTINGS_FILE), &stamped)
    }

    /// Migrate the pre-multiprovider `anthropic` block into the new `llm` model
    /// plus the OS keychain. Returns the plaintext API key that should be moved
    /// into the keychain (the caller stores it, since keychain access lives in
    /// the app crate). Mutates `self`: blanks the legacy key/model/max_tokens
    /// and seeds the `anthropic` provider profile from any legacy overrides.
    /// Idempotent — a second run finds nothing to migrate and returns `None`.
    pub fn migrate_legacy_anthropic(&mut self) -> Option<String> {
        let key = self.anthropic.api_key.take().filter(|k| !k.is_empty());
        let legacy_model = self.anthropic.model.take().filter(|m| !m.is_empty());
        let legacy_max_tokens = self.anthropic.max_tokens.take();

        if legacy_model.is_some() || legacy_max_tokens.is_some() {
            let profile = self
                .llm
                .providers
                .entry("anthropic".to_string())
                .or_insert_with(|| builtin_profile("anthropic").expect("anthropic preset exists"));
            if let Some(model) = legacy_model {
                profile.model = model;
            }
            if let Some(max_tokens) = legacy_max_tokens {
                profile.max_tokens = max_tokens;
            }
        }

        key
    }

    /// Effective default tempo in BPM (`audio.default_tempo` or [`DEFAULT_TEMPO`]).
    pub fn default_tempo(&self) -> f64 {
        self.audio.default_tempo.unwrap_or(DEFAULT_TEMPO)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tempo_falls_back_when_unset() {
        let mut s = UserSettings::default();
        assert_eq!(s.default_tempo(), DEFAULT_TEMPO);
        s.audio.default_tempo = Some(138.0);
        assert_eq!(s.default_tempo(), 138.0);
        s.audio.default_tempo = None;
        assert_eq!(s.default_tempo(), DEFAULT_TEMPO);
    }

    #[test]
    fn active_profile_falls_back_to_builtin() {
        // Empty providers map: resolver still returns the built-in preset.
        let llm = LlmSettings {
            active: "grok".to_string(),
            providers: BTreeMap::new(),
        };
        let p = llm.active_profile();
        assert_eq!(p.codec, "openai");
        assert_eq!(p.base_url.as_deref(), Some("https://api.x.ai/v1"));
    }

    #[test]
    fn unknown_active_falls_back_to_anthropic() {
        let llm = LlmSettings {
            active: "does-not-exist".to_string(),
            providers: BTreeMap::new(),
        };
        assert_eq!(llm.active_profile().codec, "anthropic");
    }

    #[test]
    fn migrate_moves_key_and_seeds_profile() {
        let mut s = UserSettings::default();
        s.anthropic.api_key = Some("sk-legacy".to_string());
        s.anthropic.model = Some("claude-opus-4-8".to_string());
        s.anthropic.max_tokens = Some(12345);

        let key = s.migrate_legacy_anthropic();
        assert_eq!(key.as_deref(), Some("sk-legacy"));
        // Legacy fields blanked.
        assert!(s.anthropic.api_key.is_none());
        assert!(s.anthropic.model.is_none());
        assert!(s.anthropic.max_tokens.is_none());
        // Anthropic profile seeded from the legacy overrides.
        let p = &s.llm.providers["anthropic"];
        assert_eq!(p.model, "claude-opus-4-8");
        assert_eq!(p.max_tokens, 12345);

        // Idempotent: a second run finds nothing to migrate.
        assert!(s.migrate_legacy_anthropic().is_none());
    }

    #[test]
    fn whats_new_after_an_update_names_the_previous_version() {
        let mut s = UserSettings {
            first_run_done: true,
            last_seen_version: Some("0.1.0-alpha.24".into()),
            ..Default::default()
        };
        assert_eq!(
            s.take_whats_new("0.1.0-alpha.26"),
            Some(WhatsNew {
                since: Some("0.1.0-alpha.24".into()),
                current: "0.1.0-alpha.26".into(),
            })
        );
        assert_eq!(s.last_seen_version.as_deref(), Some("0.1.0-alpha.26"));
        // Shown once.
        assert_eq!(s.take_whats_new("0.1.0-alpha.26"), None);
    }

    #[test]
    fn whats_new_skips_fresh_installs_but_not_existing_users() {
        let mut fresh = UserSettings::default();
        assert_eq!(fresh.take_whats_new("0.1.0-alpha.26"), None);
        assert_eq!(fresh.last_seen_version.as_deref(), Some("0.1.0-alpha.26"));

        let mut existing = UserSettings {
            first_run_done: true,
            ..Default::default()
        };
        assert_eq!(
            existing.take_whats_new("0.1.0-alpha.26"),
            Some(WhatsNew {
                since: None,
                current: "0.1.0-alpha.26".into()
            })
        );
    }
}
