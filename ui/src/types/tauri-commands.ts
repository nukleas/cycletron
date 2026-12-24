// Mirror of Rust `FileDoc`, `Frontmatter`, `CurrentFile`, `SessionSnapshot`.
// Regenerate by hand when the Rust types change.

export interface Frontmatter {
    name: string | null;
    bpm: number | null;
    tags: string[];
    created: string | null;
}

export interface FileDoc {
    path: string;
    code: string;
    frontmatter: Frontmatter | null;
}

export interface CurrentFile {
    path: string | null;
    name: string | null;
    /** The code as last saved or loaded; null for a buffer with no file. */
    saved_code: string | null;
}

/** Mirror of Rust `ToolCategory` (kebab-case on the wire). */
export type ToolCategory =
    | 'invalid-code'
    | 'not-applied'
    | 'not-found'
    | 'bad-argument'
    | 'precondition'
    | 'budget-exhausted'
    | 'policy-blocked'
    | 'path-denied'
    | 'conflict'
    | 'io'
    | 'truncated'
    | 'unknown';

export interface ToolFinding {
    severity: string;
    code: string;
    message: string;
}

/** Mirror of Rust `ToolOutcome` — the typed envelope every agent tool returns. */
export interface ToolOutcome {
    ok: boolean;
    /** Present iff `!ok`. */
    category?: ToolCategory;
    retryable: boolean;
    /** One line for the chat row. */
    summary: string;
    /** The full result the model read. */
    text: string;
    warnings?: ToolFinding[];
    repairs?: string[];
    data?: unknown;
}

/** Mirror of Rust `ToolTrace` — one tool call persisted on an assistant turn. */
export interface ToolTrace {
    id: string;
    name: string;
    input: unknown;
    outcome: ToolOutcome;
    duration_ms: number;
}

export interface ChatMessage {
    id: string;
    role: 'user' | 'assistant' | 'system';
    content: string;
    timestamp: string;
    /** Tools this assistant turn called, in order. Absent on text-only turns. */
    tools?: ToolTrace[];
}

/** Mirror of Rust `AgentEvent` — the `agent-event` stream during `send_message`. */
export type AgentEvent =
    | {type: 'text_delta'; text: string}
    | {type: 'tool_call'; id: string; name: string; input: unknown}
    | {type: 'tool_result'; id: string; name: string; outcome: ToolOutcome; duration_ms: number}
    | {type: 'ui_action'; name: string; payload: string};

/** What `send_message` returns: the reply text, plus a line to show under it
 *  when the turn did not finish (cut off, dropped connection, provider error). */
export interface SendReply {
    text: string;
    notice: string | null;
}

export interface SessionSnapshot {
    schema_version?: number;
    file_path: string | null;
    code: string;
    bpm: number;
    messages: ChatMessage[];
    saved_at: string;
    show_path?: string | null;
    show_text?: string | null;
    show_dirty?: boolean;
}

export interface CleanupReport {
    notes_before: number;
    notes_after: number;
    removed_short: number;
    removed_duplicates: number;
    /** Fragments folded into a held note. */
    merged: number;
    /** Notes moved onto the snap grid. */
    snapped: number;
    velocity_adjusted: number;
}

export interface MidiImport {
    code: string;
    bpm: number;
    source_path: string;
    cleanup: CleanupReport;
}

export interface MidiTrackInfo {
    index: number;
    channel: number | null;
    program: number | null;
    name: string | null;
    note_count: number;
    is_drum: boolean;
    pitch_min: number | null;
    pitch_max: number | null;
}

export interface MidiMetadata {
    bpm: number;
    cycle_len: number;
    tracks: MidiTrackInfo[];
    duration_secs: number;
    note_count: number;
    pitch_min: number | null;
    pitch_max: number | null;
    pitch_range_label: string;
    max_polyphony: number;
    channel_count: number;
    programs: number[];
}

/// Mirror of `settings::WhatsNew`: show releases after `since` up to `current`.
export interface WhatsNew {
    since: string | null;
    current: string;
}

export interface AppInfo {
    name: string;
    version: string;
    identifier: string;
    tauri_version: string;
}

/** Result of offline `export_audio` (WAV/MP3/stems via OfflineRenderer). */
export interface ExportAudioResult {
    paths: string[];
    stem_paths: string[];
    duration_secs: number;
    bpm: number;
    sample_rate: number;
    clipped_samples: number;
    notes: string[];
}

/** Result of `export_midi`. */
export interface ExportMidiResult {
    path: string;
    cycles: number;
    bpm: number;
    note_count: number;
}

/** An interrupted `.part` recording found on disk by `recording_orphans`. */
export interface RecordingOrphan {
    part_path: string;
    final_path: string;
    bytes: number;
    meta: {
        codec: string;
        sample_rate: number;
        channels: number;
        bits_per_sample: number;
    } | null;
}

export interface Snapshot {
    id: string;
    created_at_ms: number;
    size: number;
}

/** One provider's settings. The API key lives in the secrets store, not here. */
export interface ProviderProfile {
    /** Wire codec: "anthropic", "openai" (OpenAI-compatible), or "codex". */
    codec: string;
    /** Base URL for OpenAI-compatible providers; null for the Anthropic codec. */
    base_url: string | null;
    model: string;
    max_tokens: number;
}

/** Multi-provider LLM config: active provider id + per-provider profiles. */
export interface LlmSettings {
    active: string;
    providers: Record<string, ProviderProfile>;
}

export interface AudioOverrides {
    default_tempo: number | null;
    output_device_id?: string | null;
}

export interface UpdaterSettings {
    auto_check: boolean;
}

export interface NotificationSettings {
    enabled: boolean;
}

export interface MetronomeSettings {
    enabled: boolean;
    volume: number;
}

/** Which sample set live playback + export resolve sounds from — a set id
 *  from the `sample_sets` registry ('cycletron' = bundled default). */
export interface SampleSetSettings {
    active: string;
}

/** Mirror of `sample_sets::SetStatus` (one registry entry + download state). */
export interface SampleSetStatus {
    id: string;
    label: string;
    /** One line: what the set adds and under what license. */
    description: string;
    builtin: boolean;
    ready: boolean;
    files: number;
    bytes: number;
    /** Manifest sources in precedence order (first manifest owning a bank wins). */
    sources: string[];
}

/** Payload of the `sample-set-progress` event. */
export interface SampleSetProgress {
    set: string;
    source: string;
    done: number;
    total: number;
}

/** Emitted when a source finished but upstream had dead links (`sample-set-notice`).
 *  The download succeeded; these entries were pruned from the local manifest. */
export interface SampleSetNotice {
    set: string;
    source: string;
    missing: number;
    total: number;
    /** Banks that lost every sample and were removed outright. */
    droppedBanks: string[];
    firstError: string;
}

/** Mirror of `packs::PackSummary`: an installed pack, enabled or not. */
export interface PackSummary {
    id: string;
    name: string;
    version: string;
    spdx: string;
    description: string;
    tags: string[];
    banks: Array<{name: string; files: string[]}>;
    viz: Array<{id: string; built: boolean; modes: string[]; palettes: string[]}>;
    songs: string[];
    shows: string[];
    enabled: boolean;
    viz_trusted: boolean;
    path: string;
}

/** One source of the active downloaded set (`get_active_sample_set_manifests`). */
export interface SampleSourceManifest {
    id: string;
    /** Directory the manifest's relative paths resolve against. */
    dir: string;
    /** strudel.json contents: bank → files (array), note-map, or single path. */
    manifest: Record<string, string | string[] | Record<string, string>>;
}

export interface EditorSettings {
    assist_enabled: boolean;
}

export interface MidiDeviceInfo {
    id: string;
    name: string;
}

export interface PadTrigger {
    /// "cc" or "note".
    kind: 'cc' | 'note';
    /// CC number or note number.
    value: number;
}

export interface PadAssignment {
    trigger: PadTrigger;
    /// Action id, e.g. "togglePlay", "stop", "hush", "evaluate", "commit", "clear", "newTrack".
    action: string;
}

export interface MidiInputSettings {
    device_id: string | null;
    cc_gain: number;
    cc_bpm: number;
    monitor_enabled: boolean;
    monitor_instrument: string;
    monitor_gain: number;
    pad_assignments: PadAssignment[];
}

export interface ProviderTestResult {
    latency_ms: number;
    tools_supported: boolean;
    message: string;
}

export interface UserSettings {
    schema_version?: number;
    llm: LlmSettings;
    audio: AudioOverrides;
    updater: UpdaterSettings;
    notifications: NotificationSettings;
    metronome: MetronomeSettings;
    editor: EditorSettings;
    midi_input: MidiInputSettings;
    samples: SampleSetSettings;
    follow_desktop_theme: boolean;
    first_run_done: boolean;
    /** App version last launched; drives What's New after an update. */
    last_seen_version: string | null;
    /** User has explicitly turned the AI assistant on. Off by default. */
    ai_consent: boolean;
}

/// Mirror of `commands::ImportMidiOptions`. Keys are camelCase to match the
/// serde rename on the Rust side.
export interface ImportMidiOptions {
    notesPerBar?: number;
    autoResolution?: boolean;
    barLimit?: number;
    compact?: boolean;
    compose?: boolean;
    sectionNaming?: 'heuristic' | 'generic';
    detectDrumNames?: boolean;
    instrumentMode?: 'hybrid' | 'waveforms' | 'gm' | 'auto';
    drumBank?: 'simple' | '808' | '909' | '707' | 'linn' | 'dmx' | 'auto';
    includedChannels?: number[];
    /** Master cleanup switch. false disables all cleanup knobs. Default true. */
    cleanup?: boolean;
    /** Drop notes shorter than 1/N of a quarter. 0 = off. */
    shortNoteDivisor?: number;
    removeDuplicates?: boolean;
    /** Join same-pitch re-triggers when one note is shorter than 1/N of a quarter. 0 = off. */
    mergeFragmentDivisor?: number;
    /** Snap onsets/releases to N steps per bar. 0 = off. */
    snapPerBar?: number;
    velocityMode?: 'off' | 'moderate' | 'strong';
}

/** Mirror of Rust `VizPackSource`: a built visualizer pack found in the library. */
export interface VizPackSource {
    id: string;
    path: string;
    source: string;
}

/** Mirror of Rust `WorkspaceFolder`: an extra project folder attached to the Files panel. */
export interface WorkspaceFolder {
    path: string;
    name: string;
    available: boolean;
}

/** Mirror of Rust `WorkspaceRoots`: the primary Cycletron Library plus attached folders. */
export interface WorkspaceRoots {
    library_root: string;
    folders: WorkspaceFolder[];
}
