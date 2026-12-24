//! Downloadable sample sets — a small registry, package-manager style.
//!
//! A **sample set** is an ordered list of `strudel.json` manifest sources;
//! the order is the mapping: the first manifest owning a bank name wins,
//! exactly like strudio's registration order. Built in:
//!
//! - `cycletron` — the bundled, license-audited set (always ready, nothing to
//!   download; export resolves it from the app's resource dir).
//! - the downloadable [`BUILTIN_SETS`]: the strudio defaults, the strudel.cc
//!   defaults, and the individual packs those are made of (drum machines,
//!   VCSL, mridangam) so nobody downloads 300 MB for one kit.
//!
//! Users can define more sets in `{app_data}/sample-sets.json`:
//!
//! ```json
//! [{"id": "my-breaks", "label": "My breaks",
//!   "sources": ["github:user/breaks-pack", "https://example.com/kit.json"]}]
//! ```
//!
//! Downloads land in `{app_cache}/sample-sets/sources/<slug>/`, one dir per
//! *source*, so sets that share a source (VCSL is in both `vcsl` and
//! `strudel-cc`) share one download. Nothing is redistributed by us: the user's
//! machine fetches from the same upstream URLs the strudel-rs engine streams
//! from. Per source we write a *localized* `strudel.json` — the upstream
//! manifest with `_base` stripped, resolved against its own directory —
//! atomically and **last**, so its presence marks the source complete
//! (interrupted downloads resume by skipping files that already exist).

use cycletron_render::SampleSetPaths;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use strudel_audio::default_sources;
use tauri::{Emitter, Manager};
use tokio::sync::Semaphore;

/// The always-ready bundled set. Not listed in [`definitions`]' downloadable
/// entries' cache dirs — export resolves it from the Tauri resource dir.
pub const BUNDLED_SET_ID: &str = "cycletron";

/// User-defined set registry, relative to the app data dir.
const REGISTRY_FILE: &str = "sample-sets.json";

/// Concurrent file downloads per source. Dirt-Samples is ~1,800 raw
/// GitHub fetches; keep this modest to stay under rate limits.
const CONCURRENCY: usize = 6;
const RETRIES: u32 = 3;

/// Localized per-source manifest filename (written last = completion marker).
const LOCAL_MANIFEST: &str = "strudel.json";

static DOWNLOAD_RUNNING: AtomicBool = AtomicBool::new(false);

/// One sample set: an id, a human label, and manifest sources in precedence
/// order (`github:user/repo[/branch]` or a direct manifest URL).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetDefinition {
    pub id: String,
    pub label: String,
    /// One line for the Samples manager: what it adds and under what license.
    #[serde(default)]
    pub description: String,
    pub sources: Vec<String>,
}

/// A definition plus its on-disk download state, for the Preferences UI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetStatus {
    pub id: String,
    pub label: String,
    pub description: String,
    /// Built-in sets can't be edited away; the bundled one can't be removed.
    pub builtin: bool,
    /// Bundled set: always true. Others: every source's localized manifest
    /// is on disk.
    pub ready: bool,
    pub files: u64,
    pub bytes: u64,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadProgress<'a> {
    set: &'a str,
    source: &'a str,
    done: usize,
    total: usize,
}

/// Emitted once per source that finished with dead upstream links. The
/// download succeeded — this says what the set came up short by, so the UI
/// doesn't have to present "done" and "8 files 404'd" as the same thing.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadNotice<'a> {
    set: &'a str,
    source: &'a str,
    missing: usize,
    total: usize,
    /// Banks that lost every one of their samples and were removed outright.
    dropped_banks: &'a [String],
    first_error: &'a str,
}

/// A source's localized manifest, handed to the frontend so live playback
/// can lazy-load banks from the same files export renders from.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceManifest {
    pub id: String,
    /// Directory the manifest's relative paths resolve against.
    pub dir: String,
    pub manifest: serde_json::Value,
}

/// Resolve strudel's `github:user/repo[/branch]` (and other special) source
/// URLs to their manifest URL — the engine's own resolver, so a set's
/// sources mean exactly what they'd mean to `strudio`.
fn resolve_source_url(url: &str) -> String {
    strudel_sounds::resolve_special_url(url).into_owned()
}

/// Cache dir names are capped for filesystem sanity.
const SLUG_MAX: usize = 48;
/// Hex characters of URL digest appended to a shortened slug.
const SLUG_HASH_LEN: usize = 8;

/// Readable, filesystem-safe fragment of a source URL for its cache dir name.
///
/// Anything long enough to need shortening carries a digest of the full URL,
/// because a bare truncation is not collision-free: the dough-samples sources
/// (`piano.json`, `vcsl.json`, `tidal-drum-machines.json`) share a path and
/// differ only *past* the cap, so all three used to resolve to one directory.
/// The damage was silent and specific — `is_ready` found whichever manifest had
/// been downloaded first and reported the other sets as downloaded too, then
/// activating one loaded the wrong samples. The drum-machines set showed a
/// single `piano` bank and no drum machines at all.
fn source_slug(url: &str) -> String {
    let trimmed = url
        .strip_prefix("github:")
        .or_else(|| url.strip_prefix("https://"))
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url)
        .trim_end_matches("/strudel.json")
        .trim_end_matches(".json");
    let mut slug: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        return "source".into();
    }
    if slug.len() <= SLUG_MAX {
        return slug;
    }

    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(url.as_bytes());
    let hash: String = digest
        .iter()
        .take(SLUG_HASH_LEN / 2)
        .map(|b| format!("{b:02x}"))
        .collect();
    slug.truncate(SLUG_MAX - SLUG_HASH_LEN - 1);
    let head = slug.trim_end_matches('-');
    format!("{head}-{hash}")
}

/// A built-in downloadable set. Sources are in registration order — the
/// first manifest owning a bank name wins, so `bd` in `strudel` is
/// uzu-drumkit's rather than Dirt-Samples', exactly as in strudio.
struct BuiltinSet {
    id: &'static str,
    label: &'static str,
    description: &'static str,
    sources: &'static [&'static str],
}

/// The downloadable sets every install offers. The two "defaults" sets
/// reproduce another player's startup palette in its precedence order; the
/// single-pack sets exist so a user who only wants the drum machines does
/// not have to fetch Dirt-Samples too. Sources are shared on disk, so
/// activating `strudel-cc` after `vcsl` only fetches what is missing.
const BUILTIN_SETS: &[BuiltinSet] = &[
    BuiltinSet {
        id: "strudel",
        label: "strudel-rs (strudio defaults)",
        description: "What `strudio play` registers: Salamander piano (CC-BY), uzu drumkit \
                      (Unlicense), uzu wavetables, then all of Dirt-Samples (no license). ~300 MB.",
        sources: &[
            default_sources::PIANO,
            default_sources::UZU_DRUMKIT,
            default_sources::UZU_WAVETABLES,
            default_sources::DIRT_SAMPLES,
        ],
    },
    BuiltinSet {
        id: "strudel-cc",
        label: "strudel.cc defaults",
        description: "What strudel.cc loads at startup, in its order: piano, VCSL, 71 drum \
                      machines, uzu drumkit + wavetables, mridangam, then Dirt-Samples. The largest set.",
        sources: &[
            default_sources::PIANO,
            default_sources::VCSL_SAMPLES,
            default_sources::TIDAL_DRUM_MACHINES,
            default_sources::UZU_DRUMKIT,
            default_sources::UZU_WAVETABLES,
            default_sources::MRIDANGAM,
            default_sources::DIRT_SAMPLES,
        ],
    },
    BuiltinSet {
        id: "drum-machines",
        label: "Drum machines",
        description: "71 classic boxes from tidal-drum-machines (no license file upstream): \
                      s(\"bd sd\").bank(\"RolandTR909\"), AkaiMPC60, LinnDrum, OberheimDMX, YamahaRX5…",
        sources: &[default_sources::TIDAL_DRUM_MACHINES],
    },
    BuiltinSet {
        id: "vcsl",
        label: "VCSL orchestral & world",
        description: "Versilian Community Sample Library (CC0): 128 real instruments — kalimba, \
                      marimba, vibraphone, harp, ocarina, recorders, gong, timpani, didgeridoo…",
        sources: &[default_sources::VCSL_SAMPLES],
    },
    BuiltinSet {
        id: "mridangam",
        label: "Mridangam",
        description: "South Indian mridangam strokes (ta, dhi, thom…) by Arthur Carabott and \
                      Harishankar V Menon, CC-BY-SA.",
        sources: &[default_sources::MRIDANGAM],
    },
];

fn builtin_definitions() -> Vec<SetDefinition> {
    BUILTIN_SETS
        .iter()
        .map(|b| SetDefinition {
            id: b.id.into(),
            label: b.label.into(),
            description: b.description.into(),
            sources: b.sources.iter().map(|s| (*s).to_string()).collect(),
        })
        .collect()
}

fn is_builtin(id: &str) -> bool {
    id == BUNDLED_SET_ID || BUILTIN_SETS.iter().any(|b| b.id == id)
}

/// All downloadable set definitions: [`BUILTIN_SETS`] plus any user-defined
/// sets from `{app_data}/sample-sets.json`. (The bundled `cycletron` set is
/// not in this list — it has no sources to download.)
pub fn definitions(app: &tauri::AppHandle) -> Vec<SetDefinition> {
    let mut defs = builtin_definitions();
    let Ok(data_dir) = app.path().app_data_dir() else {
        return defs;
    };
    let path = data_dir.join(REGISTRY_FILE);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return defs;
    };
    match serde_json::from_str::<Vec<SetDefinition>>(&raw) {
        Ok(user_defs) => {
            for def in user_defs {
                let id_ok = !def.id.is_empty()
                    && def
                        .id
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
                if !id_ok || def.id == BUNDLED_SET_ID || defs.iter().any(|d| d.id == def.id) {
                    tracing::warn!(
                        target: "cycletron::sample_sets",
                        id = def.id,
                        "skipping sample-set definition (invalid or duplicate id; use lowercase a-z, 0-9, '-')"
                    );
                    continue;
                }
                if def.sources.is_empty() {
                    tracing::warn!(
                        target: "cycletron::sample_sets",
                        id = def.id,
                        "skipping sample-set definition with no sources"
                    );
                    continue;
                }
                defs.push(def);
            }
        }
        Err(e) => {
            tracing::warn!(
                target: "cycletron::sample_sets",
                path = %path.display(),
                error = %e,
                "could not parse sample-set registry"
            );
        }
    }
    defs
}

fn definition(app: &tauri::AppHandle, set_id: &str) -> Result<SetDefinition, String> {
    definitions(app)
        .into_iter()
        .find(|d| d.id == set_id)
        .ok_or_else(|| format!("unknown sample set '{set_id}'"))
}

fn sets_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let cache = app
        .path()
        .app_cache_dir()
        .map_err(|e| format!("could not resolve app cache dir: {e}"))?;
    let root = cache.join("sample-sets");
    migrate_per_set_layout(&root);
    Ok(root)
}

/// Sub-directory of the sets root holding one dir per downloaded source.
const SOURCES_DIR: &str = "sources";

/// Cache dir for one source, shared by every set that lists it.
fn source_dir(root: &Path, url: &str) -> PathBuf {
    root.join(SOURCES_DIR).join(source_slug(url))
}

/// Per-source cache dirs for a set, in precedence order.
fn source_dirs(app: &tauri::AppHandle, def: &SetDefinition) -> Result<Vec<PathBuf>, String> {
    let root = sets_root(app)?;
    Ok(def
        .sources
        .iter()
        .map(|url| source_dir(&root, url))
        .collect())
}

/// Forward-only migration from the original `<set-id>/<NN>-<slug>/` layout
/// (one copy per set) to `sources/<slug>/`. Renames are free. When two sets
/// held the same source, a complete copy (one with its manifest, which a
/// download writes last) is kept over a partial one; `read_dir` order decides
/// nothing. Runs on every root lookup but is a single `read_dir` once nothing
/// is left to move.
fn migrate_per_set_layout(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let sources = root.join(SOURCES_DIR);
    for set_dir in entries.flatten().map(|e| e.path()) {
        if !set_dir.is_dir() || set_dir.file_name().is_some_and(|n| n == SOURCES_DIR) {
            continue;
        }
        let Ok(subdirs) = std::fs::read_dir(&set_dir) else {
            continue;
        };
        for old in subdirs.flatten().map(|e| e.path()) {
            let Some(name) = old.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // `<NN>-<slug>`: two digits, a dash, the slug.
            let Some(slug) = name.get(3..).filter(|_| {
                name.len() > 3
                    && name.as_bytes()[..2].iter().all(u8::is_ascii_digit)
                    && &name[2..3] == "-"
            }) else {
                continue;
            };
            let dest = sources.join(slug);
            let complete = |dir: &Path| dir.join(LOCAL_MANIFEST).is_file();
            let result = if !dest.exists() {
                std::fs::create_dir_all(&sources).and_then(|()| std::fs::rename(&old, &dest))
            } else if complete(&dest) || !complete(&old) {
                std::fs::remove_dir_all(&old)
            } else {
                // The copy moved earlier is partial and this one finished.
                std::fs::remove_dir_all(&dest).and_then(|()| std::fs::rename(&old, &dest))
            };
            if let Err(e) = result {
                tracing::warn!(
                    target: "cycletron::sample_sets",
                    from = %old.display(),
                    to = %dest.display(),
                    error = %e,
                    "could not migrate sample-set source dir"
                );
            }
        }
        // Empty once every source moved; leave it alone otherwise.
        let _ = std::fs::remove_dir(&set_dir);
    }
}

/// The localized manifest paths for a set, in precedence order. Errors on an
/// unknown set id; the bundled set has no manifest paths here.
pub fn manifest_paths(app: &tauri::AppHandle, set_id: &str) -> Result<Vec<PathBuf>, String> {
    let def = definition(app, set_id)?;
    Ok(source_dirs(app, &def)?
        .into_iter()
        .map(|d| d.join(LOCAL_MANIFEST))
        .collect())
}

pub fn is_ready(app: &tauri::AppHandle, set_id: &str) -> bool {
    set_id == BUNDLED_SET_ID
        || manifest_paths(app, set_id).is_ok_and(|paths| paths.iter().all(|p| p.is_file()))
}

/// Every known set with its download state — the bundled set first, then the
/// downloadable definitions. Drives the Preferences "Sample set" list.
#[tauri::command]
pub fn list_sample_sets(app_handle: tauri::AppHandle) -> Result<Vec<SetStatus>, String> {
    let mut out = vec![SetStatus {
        id: BUNDLED_SET_ID.into(),
        label: "Cycletron (bundled)".into(),
        description: "The license-audited offline kit that ships with the app: Fischer 808 drums, \
                      three drum machines, VCSL percussion colors, Clean-Samples melodic slices."
            .into(),
        builtin: true,
        ready: true,
        files: 0,
        bytes: 0,
        sources: Vec::new(),
    }];
    for def in definitions(&app_handle) {
        let dirs = source_dirs(&app_handle, &def)?;
        let (mut files, mut bytes) = (0, 0);
        for dir in &dirs {
            let (f, b) = dir_stats(dir);
            files += f;
            bytes += b;
        }
        out.push(SetStatus {
            builtin: is_builtin(&def.id),
            ready: dirs.iter().all(|d| d.join(LOCAL_MANIFEST).is_file()),
            files,
            bytes,
            id: def.id,
            label: def.label,
            description: def.description,
            sources: def.sources,
        });
    }
    Ok(out)
}

/// The active set's localized manifests for the frontend's live sample
/// loader — `None` when the bundled set is active (frontend loads its
/// bundled banks as always).
#[tauri::command]
pub fn get_active_sample_set_manifests(
    app_handle: tauri::AppHandle,
) -> Result<Option<Vec<SourceManifest>>, String> {
    let active = app_handle
        .state::<crate::state::AppState>()
        .user_settings
        .lock()
        .samples
        .active
        .clone();
    if active == BUNDLED_SET_ID {
        return Ok(None);
    }
    let def = definition(&app_handle, &active)?;
    let dirs = source_dirs(&app_handle, &def)?;
    let mut out = Vec::with_capacity(dirs.len());
    for (dir, url) in dirs.iter().zip(&def.sources) {
        let raw = std::fs::read_to_string(dir.join(LOCAL_MANIFEST)).map_err(|_| {
            format!("sample set '{active}' is not downloaded — download it in the Samples manager")
        })?;
        let manifest =
            serde_json::from_str(&raw).map_err(|e| format!("corrupt manifest for '{url}': {e}"))?;
        out.push(SourceManifest {
            id: source_slug(url),
            dir: dir.to_string_lossy().into_owned(),
            manifest,
        });
    }
    Ok(Some(out))
}

/// The source dirs deleting a set removes: all of them except the ones the
/// active set plays from. Other sets sharing a source lose it too (the UI names
/// them first). Keeping sources for every set that lists them would delete
/// nothing, since each built-in source belongs to two sets.
fn removable_dirs(target: Vec<PathBuf>, active: &[PathBuf]) -> Vec<PathBuf> {
    target
        .into_iter()
        .filter(|dir| !active.contains(dir))
        .collect()
}

/// Delete a downloaded set's cache (definition stays; it can be re-downloaded).
#[tauri::command]
pub async fn remove_sample_set(set_id: String, app_handle: tauri::AppHandle) -> Result<(), String> {
    if set_id == BUNDLED_SET_ID {
        return Err("the bundled set cannot be removed".into());
    }
    let active = app_handle
        .state::<crate::state::AppState>()
        .user_settings
        .lock()
        .samples
        .active
        .clone();
    if active == set_id {
        return Err("this set is in use; switch to another set before removing it".into());
    }
    if DOWNLOAD_RUNNING.load(Ordering::SeqCst) {
        return Err("a sample-set download is running; wait for it to finish".into());
    }
    let target = source_dirs(&app_handle, &definition(&app_handle, &set_id)?)?;
    // The bundled set has no sources; an unknown active id plays the bundled set.
    let in_use = match definition(&app_handle, &active) {
        Ok(def) => source_dirs(&app_handle, &def)?,
        Err(_) => Vec::new(),
    };
    let dirs_to_remove = removable_dirs(target, &in_use);
    if dirs_to_remove.is_empty() {
        return Err("the active set uses all of this set's samples".into());
    }
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        for dir in dirs_to_remove {
            if dir.exists() {
                std::fs::remove_dir_all(&dir)
                    .map_err(|e| format!("could not remove sample set: {e}"))?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;
    refresh_bank_names(&app_handle);
    Ok(())
}

/// Download every source of a set. Resumable: files already on disk are
/// skipped, and a source with its localized manifest present is skipped
/// entirely. Emits `sample-set-progress` events (`{set, source, done, total}`).
#[tauri::command]
pub async fn download_sample_set(
    set_id: String,
    app_handle: tauri::AppHandle,
) -> Result<Vec<SetStatus>, String> {
    if set_id == BUNDLED_SET_ID {
        return Err("the bundled set is always available".into());
    }
    if DOWNLOAD_RUNNING.swap(true, Ordering::SeqCst) {
        return Err("a sample-set download is already running".into());
    }
    struct DownloadGuard;
    impl Drop for DownloadGuard {
        fn drop(&mut self) {
            DOWNLOAD_RUNNING.store(false, Ordering::SeqCst);
        }
    }
    let _guard = DownloadGuard;
    download_all(&app_handle, &set_id).await?;
    drop(_guard);
    refresh_bank_names(&app_handle);
    list_sample_sets(app_handle)
}

/// The active set's banks split by how the engine treats `note()` on them.
/// The manifest shape decides: an object (note-name → file) bank is pitched —
/// the engine picks the nearest recorded note and repitches; an array/string
/// bank is indexed one-shots — `note()` rate-repitches from an assumed C3
/// root (`:n` selects variants), so quality degrades at extreme intervals.
#[derive(Debug, Clone, Default)]
pub struct ActiveSetBanks {
    pub pitched: Vec<String>,
    pub one_shots: Vec<String>,
    /// Drum-machine kits: one-shot banks named `{Machine}_{voice}` with a
    /// CamelCase machine prefix (`RolandTR909_bd`), the form `.bank()` targets.
    /// Grouped so the agent sees 71 machines with their voices instead of
    /// 683 flat bank names.
    pub machines: Vec<MachineBanks>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MachineBanks {
    pub machine: String,
    pub voices: Vec<String>,
}

impl ActiveSetBanks {
    pub fn is_empty(&self) -> bool {
        self.pitched.is_empty() && self.one_shots.is_empty() && self.machines.is_empty()
    }

    /// Classify bank names from manifests in precedence order (first owner
    /// wins). `is_pitched` is the manifest shape: an object bank is
    /// note-mapped, an array/string bank is indexed one-shots.
    fn classify<'a>(banks: impl IntoIterator<Item = (&'a str, bool)>) -> Self {
        let mut seen = std::collections::HashSet::new();
        let mut out = Self::default();
        let mut machines: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for (key, is_pitched) in banks {
            if key.starts_with('_') || !seen.insert(key.to_string()) {
                continue;
            }
            if is_pitched {
                out.pitched.push(key.to_string());
            } else if let Some((machine, voice)) = machine_voice(key) {
                machines
                    .entry(machine.to_string())
                    .or_default()
                    .push(voice.to_string());
            } else {
                out.one_shots.push(key.to_string());
            }
        }
        out.pitched.sort();
        out.one_shots.sort();
        out.machines = machines
            .into_iter()
            .map(|(machine, mut voices)| {
                voices.sort();
                MachineBanks { machine, voices }
            })
            .collect();
        out
    }
}

/// Split `RolandTR909_bd` into `("RolandTR909", "bd")`. Only a CamelCase
/// prefix counts as a machine — lowercase underscore names (`balafon_hard`,
/// `wt_digital`) are ordinary banks.
fn machine_voice(key: &str) -> Option<(&str, &str)> {
    let (machine, voice) = key.split_once('_')?;
    let camel = machine.starts_with(|c: char| c.is_ascii_uppercase())
        && machine.chars().all(|c| c.is_ascii_alphanumeric());
    (camel && !voice.is_empty() && voice.chars().all(|c| c.is_ascii_alphanumeric()))
        .then_some((machine, voice))
}

/// Classified bank names of the active set (empty for the bundled set or when
/// the active set isn't fully downloaded). Feeds the agent's catalog and the
/// Sounds panel. First-manifest-wins: a bank's shape comes from the source
/// that owns it.
pub fn active_set_banks(app: &tauri::AppHandle) -> ActiveSetBanks {
    let active = app
        .state::<crate::state::AppState>()
        .user_settings
        .lock()
        .samples
        .active
        .clone();
    if active == BUNDLED_SET_ID {
        return ActiveSetBanks::default();
    }
    let Ok(paths) = manifest_paths(app, &active) else {
        return ActiveSetBanks::default();
    };
    if !paths.iter().all(|p| p.is_file()) {
        return ActiveSetBanks::default();
    }
    let manifests: Vec<serde_json::Map<String, serde_json::Value>> = paths
        .iter()
        .filter_map(|path| {
            std::fs::read_to_string(path)
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .and_then(|m| m.as_object().cloned())
        })
        .collect();
    ActiveSetBanks::classify(
        manifests
            .iter()
            .flat_map(|obj| obj.iter().map(|(k, v)| (k.as_str(), v.is_object()))),
    )
}

/// Refresh [`crate::state::AppState::active_set_banks`] and
/// [`crate::state::AppState::sample_paths`] from disk — the agent's sound
/// catalog and the offline renderers follow the active set together.
pub fn refresh_bank_names(app: &tauri::AppHandle) {
    let banks = active_set_banks(app);
    let paths = match active_sample_set(app) {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!(target: "cycletron::samples", "offline render sample set unavailable: {e}");
            None
        }
    };
    let state = app.state::<crate::state::AppState>();
    *state.active_set_banks.lock() = banks;
    *state.sample_paths.lock() = paths;
}

/// Resolve the sample-set manifests for `active_set_id` (plus `pack_banks`),
/// falling back to the bundled `cycletron` set when `active_set_id` is unknown
/// or not yet downloaded on disk. Returns `(effective_set_id, SampleSetPaths)`.
pub fn paths_for_active_or_bundled(
    app: &tauri::AppHandle,
    active_set_id: &str,
    pack_banks: Vec<PathBuf>,
) -> Result<(String, SampleSetPaths), String> {
    if active_set_id != BUNDLED_SET_ID {
        match manifest_paths(app, active_set_id) {
            Ok(mut manifests) if manifests.iter().all(|m| m.is_file()) => {
                manifests.extend(pack_banks);
                return Ok((
                    active_set_id.to_string(),
                    SampleSetPaths::Strudel { manifests },
                ));
            }
            Ok(_) => {
                tracing::warn!(
                    target: "cycletron::samples",
                    set = active_set_id,
                    "active sample set is not downloaded; falling back to bundled set"
                );
            }
            Err(e) => {
                tracing::warn!(
                    target: "cycletron::samples",
                    set = active_set_id,
                    error = %e,
                    "unknown active sample set; falling back to bundled set"
                );
            }
        }
    }
    let manifest = crate::cli::bundled_manifest(app.package_info())?;
    Ok((
        BUNDLED_SET_ID.to_string(),
        SampleSetPaths::Cycletron {
            manifest,
            packs: pack_banks,
        },
    ))
}

/// Resolve the sample-set manifests offline renders resolve sounds from —
/// the same set live playback loads, enabled packs' banks included, so the
/// two cannot drift apart.
pub fn active_sample_set(app: &tauri::AppHandle) -> Result<SampleSetPaths, String> {
    let state = app.state::<crate::state::AppState>();
    let active = state.user_settings.lock().samples.active.clone();
    let banks_dir = app
        .path()
        .cache_dir()
        .map_err(|e| e.to_string())?
        .join("cycletron")
        .join("pack-banks");
    let packs = crate::packs::bank_manifests(&state.library_root(), &banks_dir);
    if active == BUNDLED_SET_ID {
        let manifest = app
            .path()
            .resolve(
                "cycletron.strudel.json",
                tauri::path::BaseDirectory::Resource,
            )
            .map_err(|e| format!("could not resolve bundled sample manifest: {e}"))?;
        if !manifest.is_file() {
            return Err(format!(
                "bundled sample manifest missing: {}",
                manifest.display()
            ));
        }
        return Ok(SampleSetPaths::Cycletron { manifest, packs });
    }
    let mut manifests = manifest_paths(app, &active)?;
    if manifests.iter().any(|m| !m.is_file()) {
        return Err(format!(
            "sample set '{active}' is not downloaded — download it in the Samples manager"
        ));
    }
    manifests.extend(packs);
    Ok(SampleSetPaths::Strudel { manifests })
}

async fn download_all(app: &tauri::AppHandle, set_id: &str) -> Result<(), String> {
    let def = definition(app, set_id)?;
    let dirs = source_dirs(app, &def)?;
    let client = reqwest::Client::builder()
        .user_agent(concat!("cycletron/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| format!("http client: {e}"))?;

    for (dir, source_url) in dirs.iter().zip(&def.sources) {
        if dir.join(LOCAL_MANIFEST).is_file() {
            continue; // already complete
        }
        download_source(app, &client, set_id, source_url, dir).await?;
    }
    Ok(())
}

async fn download_source(
    app: &tauri::AppHandle,
    client: &reqwest::Client,
    set_id: &str,
    source_url: &str,
    dir: &Path,
) -> Result<(), String> {
    let manifest_url = resolve_source_url(source_url);
    let raw = fetch_text(client, &manifest_url)
        .await
        .map_err(|e| format!("could not fetch manifest '{source_url}': {e}"))?;
    let mut manifest: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("could not parse manifest '{source_url}': {e}"))?;
    let obj = manifest
        .as_object_mut()
        .ok_or_else(|| format!("manifest '{source_url}' is not a JSON object"))?;

    // Base for relative entries: `_base` when present, else the manifest
    // URL's directory (same derivation the engine's loader uses).
    let base = match obj.remove("_base").as_ref().and_then(|b| b.as_str()) {
        Some(b) => resolve_source_url(b),
        None => match manifest_url.rfind('/') {
            Some(i) => manifest_url[..=i].to_string(),
            None => String::new(),
        },
    };
    let base = base.trim_end_matches('/').to_string();

    let rel_paths = relative_sample_paths(&manifest);
    let total = rel_paths.len();
    let slug = source_slug(source_url);
    tracing::info!(
        target: "cycletron::sample_sets",
        set = set_id,
        source = slug,
        total,
        "downloading sample source"
    );

    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;

    let sem = Arc::new(Semaphore::new(CONCURRENCY));
    let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut tasks = tokio::task::JoinSet::new();
    for rel in rel_paths {
        let sem = sem.clone();
        let done = done.clone();
        let client = client.clone();
        let app = app.clone();
        let set_id = set_id.to_string();
        let slug = slug.clone();
        let url = format!("{base}/{}", encode_rel_url(rel.trim_start_matches('/')));
        let dest = dir.join(&rel);
        tasks.spawn(async move {
            let _permit = sem.acquire().await;
            let result = fetch_file(&client, &url, &dest).await;
            let n = done.fetch_add(1, Ordering::SeqCst) + 1;
            if n.is_multiple_of(10) || n == total {
                let _ = app.emit(
                    "sample-set-progress",
                    DownloadProgress {
                        set: &set_id,
                        source: &slug,
                        done: n,
                        total,
                    },
                );
            }
            result.map_err(|e| (rel, format!("{url}: {}", e.message()), e))
        });
    }

    let mut gone: Vec<(String, String)> = Vec::new();
    let mut transient: Vec<String> = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(())) => {}
            Ok(Err((rel, msg, FetchError::Gone(_)))) => gone.push((rel, msg)),
            Ok(Err((_, msg, _))) => transient.push(msg),
            Err(e) => transient.push(format!("download task panicked: {e}")),
        }
    }

    // Transient failures are worth another go, so leave the source unfinished
    // (no localized manifest) and say so — finished files are kept, and the
    // next run picks up where this one stopped.
    if !transient.is_empty() {
        return Err(format!(
            "source '{source_url}': {} of {total} files failed (re-run the download to resume). First error: {}",
            transient.len(),
            transient[0]
        ));
    }

    // Files upstream no longer has: drop them from the localized manifest so
    // everything that *did* arrive is usable. Failing the source here threw
    // away 1,900 good files over 8 dead links and told the user to re-run a
    // download that could never succeed.
    if !gone.is_empty() {
        let missing: std::collections::HashSet<&str> =
            gone.iter().map(|(rel, _)| rel.as_str()).collect();
        let dropped_banks = prune_missing(&mut manifest, &missing);
        tracing::warn!(
            target: "cycletron::sample_sets",
            set = set_id,
            source = slug,
            missing = gone.len(),
            total,
            dropped_banks = ?dropped_banks,
            first_error = %gone[0].1,
            "upstream is missing files; pruned them from the localized manifest"
        );
        let _ = app.emit(
            "sample-set-notice",
            DownloadNotice {
                set: set_id,
                source: &slug,
                missing: gone.len(),
                total,
                dropped_banks: &dropped_banks,
                first_error: &gone[0].1,
            },
        );
    }

    // Everything reachable is on disk — write the localized manifest last,
    // atomically. `_base` was already stripped above; relative paths now
    // resolve against this manifest's own directory.
    crate::fs_util::write_json_atomic(&dir.join(LOCAL_MANIFEST), &manifest)
        .map_err(|e| format!("finalize manifest '{source_url}': {e}"))?;
    Ok(())
}

/// All relative sample paths in a manifest (absolute `http(s)` entries are
/// left to stream at play time, exactly like the engine treats them; `..`
/// segments are rejected so a hostile manifest can't escape its directory).
fn relative_sample_paths(manifest: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(obj) = manifest.as_object() else {
        return out;
    };
    for (key, def) in obj {
        if key.starts_with('_') {
            continue;
        }
        match def {
            serde_json::Value::String(s) => push_rel(&mut out, s),
            serde_json::Value::Array(items) => {
                for item in items {
                    if let Some(s) = item.as_str() {
                        push_rel(&mut out, s);
                    }
                }
            }
            serde_json::Value::Object(map) => {
                for note_path in map.values() {
                    if let Some(s) = note_path.as_str() {
                        push_rel(&mut out, s);
                    }
                }
            }
            _ => {}
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Percent-encode a manifest-relative path for use in a URL, without
/// double-encoding. Manifests mix both conventions: tidal-drum-machines
/// pre-encodes (`Hat%20Open.wav`) while Dirt-Samples has literal `%` in
/// filenames (`002_0_da0-50%_1000_0_R.wav`) — so `%` is only escaped when it
/// does NOT start a valid two-hex-digit escape. Spaces/`#`/`?` are always
/// escaped (raw they'd be rejected or truncated by the server). The on-disk
/// path keeps the manifest's literal spelling, matching what the engine
/// resolves when it reads the localized manifest.
fn encode_rel_url(rel: &str) -> String {
    let bytes = rel.as_bytes();
    let mut out = String::with_capacity(rel.len());
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b' ' => out.push_str("%20"),
            b'#' => out.push_str("%23"),
            b'?' => out.push_str("%3F"),
            b'%' => {
                let valid_escape = bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit)
                    && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit);
                out.push_str(if valid_escape { "%" } else { "%25" });
            }
            _ if b.is_ascii() => out.push(b as char),
            // Non-ASCII (UTF-8 continuation bytes included): hex-escape.
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Drop every `missing` relative path from a manifest, and with it any bank
/// left holding nothing. Returns the names of banks removed outright.
///
/// Mirrors the shapes [`relative_sample_paths`] reads: a bank is a bare path,
/// a list of paths, or a note→path map.
fn prune_missing(
    manifest: &mut serde_json::Value,
    missing: &std::collections::HashSet<&str>,
) -> Vec<String> {
    let Some(obj) = manifest.as_object_mut() else {
        return Vec::new();
    };
    let mut dropped = Vec::new();
    for (bank, def) in obj.iter_mut() {
        if bank.starts_with('_') {
            continue;
        }
        let emptied = match def {
            serde_json::Value::String(s) => missing.contains(s.as_str()),
            serde_json::Value::Array(items) => {
                items.retain(|i| !i.as_str().is_some_and(|s| missing.contains(s)));
                items.is_empty()
            }
            serde_json::Value::Object(map) => {
                map.retain(|_, v| !v.as_str().is_some_and(|s| missing.contains(s)));
                map.is_empty()
            }
            _ => false,
        };
        if emptied {
            dropped.push(bank.clone());
        }
    }
    for bank in &dropped {
        obj.remove(bank);
    }
    dropped
}

fn push_rel(out: &mut Vec<String>, path: &str) {
    if path.starts_with("http://") || path.starts_with("https://") {
        return;
    }
    let unsafe_path = path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || !Path::new(path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    if unsafe_path {
        tracing::warn!(target: "cycletron::sample_sets", path, "skipping unsafe manifest path");
        return;
    }
    out.push(path.to_string());
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    resp.text().await.map_err(|e| e.to_string())
}

/// Why one file failed. The distinction decides what happens to the whole
/// source: a transient failure is worth resuming, a [`FetchError::Gone`] one
/// never will be, so the set has to be able to complete without it.
#[derive(Debug)]
enum FetchError {
    /// Upstream does not have this file and will not grow it back. Third-party
    /// manifests rot: dough-samples' `vcsl.json` still points the whole
    /// `tom_mallet` bank at `Struck Membranophones/...`, a path VCSL has since
    /// nested under `Membranophones/`.
    Gone(String),
    /// Network error, 5xx, or a rate limit. Finished files are kept, so
    /// re-running the download resumes and has a real chance of succeeding.
    Transient(String),
}

impl FetchError {
    fn message(&self) -> &str {
        match self {
            Self::Gone(m) | Self::Transient(m) => m,
        }
    }
}

/// A 4xx means the server understood the request and the answer is no. Only
/// 408 (timeout) and 429 (rate limit) are worth asking again.
fn is_permanent(status: reqwest::StatusCode) -> bool {
    status.is_client_error()
        && status != reqwest::StatusCode::REQUEST_TIMEOUT
        && status != reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// Download one file with retries; skips work when `dest` already exists
/// (resume). Writes via a `.part` file + rename so a torn download never
/// masquerades as a finished sample.
async fn fetch_file(client: &reqwest::Client, url: &str, dest: &Path) -> Result<(), FetchError> {
    if dest.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| FetchError::Transient(format!("create {}: {e}", parent.display())))?;
    }

    let mut last_err = FetchError::Transient(String::new());
    for attempt in 0..RETRIES {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500 * u64::from(attempt))).await;
        }
        match try_fetch_file(client, url, dest).await {
            Ok(()) => return Ok(()),
            // Re-asking for a 404 only burns the retry budget and its backoff.
            Err(e @ FetchError::Gone(_)) => return Err(e),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

async fn try_fetch_file(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
) -> Result<(), FetchError> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| FetchError::Transient(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        let msg = format!("HTTP {status}");
        return Err(if is_permanent(status) {
            FetchError::Gone(msg)
        } else {
            FetchError::Transient(msg)
        });
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| FetchError::Transient(e.to_string()))?;
    let part = dest.with_extension(match dest.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{ext}.part"),
        None => "part".to_string(),
    });
    tokio::fs::write(&part, &bytes)
        .await
        .map_err(|e| FetchError::Transient(format!("write {}: {e}", part.display())))?;
    tokio::fs::rename(&part, dest)
        .await
        .map_err(|e| FetchError::Transient(format!("finalize {}: {e}", dest.display())))?;
    Ok(())
}

fn dir_stats(dir: &Path) -> (u64, u64) {
    const MAX_DEPTH: usize = 32;
    fn walk(dir: &Path, depth: usize, files: &mut u64, bytes: &mut u64) {
        if depth > MAX_DEPTH {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                walk(&entry.path(), depth + 1, files, bytes);
            } else if ft.is_file()
                && let Ok(meta) = entry.metadata()
            {
                *files += 1;
                *bytes += meta.len();
            }
        }
    }
    let (mut files, mut bytes) = (0, 0);
    walk(dir, 0, &mut files, &mut bytes);
    (files, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builtin_dirs(id: &str) -> Vec<PathBuf> {
        let set = BUILTIN_SETS.iter().find(|b| b.id == id).unwrap();
        set.sources
            .iter()
            .map(|url| source_dir(Path::new("/sets"), url))
            .collect()
    }

    #[test]
    fn deleting_any_builtin_set_removes_its_sources() {
        for set in BUILTIN_SETS {
            let dirs = builtin_dirs(set.id);
            assert_eq!(removable_dirs(dirs.clone(), &[]), dirs, "{}", set.id);
        }
    }

    #[test]
    fn deleting_a_set_keeps_the_active_sets_sources() {
        let left = removable_dirs(builtin_dirs("strudel-cc"), &builtin_dirs("strudel"));
        let mut expected = builtin_dirs("vcsl");
        expected.extend(builtin_dirs("drum-machines"));
        expected.extend(builtin_dirs("mridangam"));
        assert_eq!(left, expected);
        assert!(removable_dirs(builtin_dirs("vcsl"), &builtin_dirs("strudel-cc")).is_empty());
    }

    #[test]
    fn relative_paths_cover_all_manifest_shapes() {
        let manifest = serde_json::json!({
            "_base": "https://example.com/x/",
            "bd": ["bd/a.wav", "bd/b.wav"],
            "piano": {"C4": "piano/c4.mp3", "E4": "piano/e4.mp3"},
            "single": "one.wav",
            "streamed": ["https://example.com/remote.wav"],
            "evil": ["../../etc/passwd", "/abs/path.wav"],
        });
        let mut paths = relative_sample_paths(&manifest);
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "bd/a.wav",
                "bd/b.wav",
                "one.wav",
                "piano/c4.mp3",
                "piano/e4.mp3"
            ]
        );
    }

    #[test]
    fn prune_missing_drops_entries_and_empties_banks() {
        let mut manifest = serde_json::json!({
            "_base": "https://example.com/x/",
            // Every file gone: the bank itself should disappear. This is
            // dough-samples' tom_mallet, whose 8 files all 404.
            "tom_mallet": ["tom/a.wav", "tom/b.wav"],
            // Partially gone: keep the bank, drop the dead entry.
            "bd": ["bd/a.wav", "bd/gone.wav", "bd/c.wav"],
            // Note maps prune per note.
            "piano": {"C4": "piano/c4.mp3", "E4": "piano/gone.mp3"},
            // A bare-string bank that is gone.
            "single": "one.wav",
            "kept": "two.wav",
        });
        let missing = std::collections::HashSet::from([
            "tom/a.wav",
            "tom/b.wav",
            "bd/gone.wav",
            "piano/gone.mp3",
            "one.wav",
        ]);

        let mut dropped = prune_missing(&mut manifest, &missing);
        dropped.sort();
        assert_eq!(dropped, vec!["single", "tom_mallet"]);

        let obj = manifest.as_object().unwrap();
        assert!(!obj.contains_key("tom_mallet"));
        assert!(!obj.contains_key("single"));
        assert_eq!(obj["bd"], serde_json::json!(["bd/a.wav", "bd/c.wav"]));
        assert_eq!(obj["piano"], serde_json::json!({"C4": "piano/c4.mp3"}));
        assert_eq!(obj["kept"], serde_json::json!("two.wav"));
        // `_` keys are metadata, never pruned.
        assert!(obj.contains_key("_base"));
    }

    #[test]
    fn prune_missing_leaves_a_healthy_manifest_alone() {
        let before = serde_json::json!({"bd": ["bd/a.wav"], "sn": "sn/a.wav"});
        let mut manifest = before.clone();
        assert!(prune_missing(&mut manifest, &std::collections::HashSet::new()).is_empty());
        assert_eq!(manifest, before);
    }

    #[test]
    fn only_hopeless_statuses_are_permanent() {
        use reqwest::StatusCode;
        // Gone for good — pruned, never retried.
        for s in [
            StatusCode::NOT_FOUND,
            StatusCode::GONE,
            StatusCode::FORBIDDEN,
            StatusCode::UNAUTHORIZED,
        ] {
            assert!(is_permanent(s), "{s} should be permanent");
        }
        // Worth resuming — a re-run can still succeed.
        for s in [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(!is_permanent(s), "{s} should be transient");
        }
    }

    #[test]
    fn rel_url_encoding_handles_both_percent_conventions() {
        // Literal % in a Dirt-Samples filename → escaped.
        assert_eq!(
            encode_rel_url("h/002_0_da0-50%_1000_0_R.wav"),
            "h/002_0_da0-50%25_1000_0_R.wav"
        );
        // Pre-encoded TDM path → left alone (no double-encoding).
        assert_eq!(
            encode_rel_url("RolandTR909/Hat%20Open.wav"),
            "RolandTR909/Hat%20Open.wav"
        );
        assert_eq!(encode_rel_url("bd/a b#c.wav"), "bd/a%20b%23c.wav");
        assert_eq!(encode_rel_url("bd/plain.wav"), "bd/plain.wav");
    }

    #[test]
    fn github_urls_resolve_like_the_engine() {
        assert_eq!(
            resolve_source_url("github:tidalcycles/uzu-drumkit"),
            "https://raw.githubusercontent.com/tidalcycles/uzu-drumkit/main/strudel.json"
        );
        assert_eq!(
            resolve_source_url("github:tidalcycles/Dirt-Samples/master"),
            "https://raw.githubusercontent.com/tidalcycles/Dirt-Samples/master/strudel.json"
        );
        assert_eq!(
            resolve_source_url("https://example.com/x.json"),
            "https://example.com/x.json"
        );
    }

    fn builtin(id: &str) -> SetDefinition {
        builtin_definitions()
            .into_iter()
            .find(|d| d.id == id)
            .unwrap()
    }

    #[test]
    fn strudel_set_matches_strudio_registration_order() {
        assert_eq!(
            builtin("strudel").sources,
            vec![
                default_sources::PIANO,
                default_sources::UZU_DRUMKIT,
                default_sources::UZU_WAVETABLES,
                default_sources::DIRT_SAMPLES,
            ]
        );
    }

    #[test]
    fn strudel_cc_set_matches_the_website_prebake_order() {
        // website/src/repl/prebake.mjs: piano, VCSL, drum machines, uzu
        // drumkit, uzu wavetables, mridangam, then a Dirt subset. We list
        // all of Dirt last, which keeps every shared bank's owner identical.
        assert_eq!(
            builtin("strudel-cc").sources,
            vec![
                default_sources::PIANO,
                default_sources::VCSL_SAMPLES,
                default_sources::TIDAL_DRUM_MACHINES,
                default_sources::UZU_DRUMKIT,
                default_sources::UZU_WAVETABLES,
                default_sources::MRIDANGAM,
                default_sources::DIRT_SAMPLES,
            ]
        );
    }

    #[test]
    fn builtin_ids_are_unique_registry_safe_and_described() {
        let mut ids = std::collections::HashSet::new();
        for set in BUILTIN_SETS {
            assert!(ids.insert(set.id), "duplicate id {}", set.id);
            assert!(
                set.id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{} must be lowercase a-z, 0-9, '-'",
                set.id
            );
            assert!(
                !set.sources.is_empty() && !set.description.is_empty(),
                "{}",
                set.id
            );
        }
        assert!(is_builtin("strudel") && is_builtin(BUNDLED_SET_ID) && !is_builtin("my-breaks"));
    }

    #[test]
    fn single_pack_sets_reuse_the_defaults_sets_sources() {
        // Shared source dirs only pay off if the URLs are byte-identical.
        let cc = builtin("strudel-cc").sources;
        for id in ["drum-machines", "vcsl", "mridangam"] {
            for url in builtin(id).sources {
                assert!(cc.contains(&url), "{id} source {url} not in strudel-cc");
            }
        }
    }

    #[test]
    fn machine_banks_group_camelcase_prefixes_only() {
        let banks = ActiveSetBanks::classify([
            ("RolandTR909_bd", false),
            ("RolandTR909_sd", false),
            ("AkaiMPC60_hh", false),
            ("balafon_hard", false),
            ("wt_digital", false),
            ("bd", false),
            ("piano", true),
            ("_base", false),
            ("bd", false), // second manifest: first owner wins
        ]);
        assert_eq!(banks.pitched, vec!["piano"]);
        assert_eq!(banks.one_shots, vec!["balafon_hard", "bd", "wt_digital"]);
        let machines: Vec<(&str, Vec<&str>)> = banks
            .machines
            .iter()
            .map(|m| {
                (
                    m.machine.as_str(),
                    m.voices.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            machines,
            vec![("AkaiMPC60", vec!["hh"]), ("RolandTR909", vec!["bd", "sd"])]
        );
    }

    #[test]
    fn per_set_layout_migrates_to_shared_source_dirs() {
        // Two sets each held a copy of the same source; only one finished.
        // Both name orders, so `read_dir` order can't pick the survivor.
        for (complete_set, partial_set) in [("a-set", "z-set"), ("z-set", "a-set")] {
            let root = tempfile::tempdir().unwrap();
            let complete = root
                .path()
                .join(complete_set)
                .join("01-tidalcycles-uzu-drumkit");
            std::fs::create_dir_all(&complete).unwrap();
            std::fs::write(complete.join(LOCAL_MANIFEST), "{}").unwrap();
            std::fs::write(complete.join("bd.wav"), "complete").unwrap();
            let partial = root
                .path()
                .join(partial_set)
                .join("00-tidalcycles-uzu-drumkit");
            std::fs::create_dir_all(&partial).unwrap();
            std::fs::write(partial.join("bd.wav"), "partial").unwrap();

            migrate_per_set_layout(root.path());

            let shared = source_dir(root.path(), "github:tidalcycles/uzu-drumkit");
            assert!(
                shared.join(LOCAL_MANIFEST).is_file(),
                "complete copy in {complete_set} was lost"
            );
            assert_eq!(
                std::fs::read_to_string(shared.join("bd.wav")).unwrap(),
                "complete"
            );
            assert!(!root.path().join(complete_set).exists());
            assert!(!root.path().join(partial_set).exists());
            // Idempotent.
            migrate_per_set_layout(root.path());
            assert!(shared.join(LOCAL_MANIFEST).is_file());
        }
    }

    proptest::proptest! {
        /// Any number of sets holding copies of the same sources, each copy
        /// finished or not, under any set names: every source ends up in
        /// `sources/`, complete whenever some copy was, and the old set dirs
        /// are gone.
        #[test]
        fn migration_keeps_a_complete_copy(
            copies in proptest::collection::vec(
                ("[a-z]{1,6}", 0usize..3, proptest::bool::ANY),
                1..12,
            ),
        ) {
            const SLUGS: [&str; 3] = ["tidalcycles-uzu-drumkit", "yaxu-mrid", "felixroos-dough"];
            let root = tempfile::tempdir().unwrap();
            let mut want_complete = [false; 3];
            let mut present = [false; 3];
            let mut written = std::collections::HashSet::new();
            for (i, (set, slug, complete)) in copies.iter().enumerate() {
                // One copy of a source per set, as the old layout had.
                if !written.insert((set.clone(), *slug)) {
                    continue;
                }
                let dir = root.path().join(set).join(format!("{:02}-{}", i % 100, SLUGS[*slug]));
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("bd.wav"), "x").unwrap();
                if *complete {
                    std::fs::write(dir.join(LOCAL_MANIFEST), "{}").unwrap();
                }
                want_complete[*slug] |= *complete;
                present[*slug] = true;
            }

            migrate_per_set_layout(root.path());

            for (k, slug) in SLUGS.iter().enumerate() {
                let dest = root.path().join(SOURCES_DIR).join(slug);
                proptest::prop_assert_eq!(dest.is_dir(), present[k]);
                proptest::prop_assert_eq!(dest.join(LOCAL_MANIFEST).is_file(), want_complete[k], "{}", slug);
            }
            let left: Vec<_> = std::fs::read_dir(root.path())
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .filter(|n| n != SOURCES_DIR)
                .collect();
            proptest::prop_assert!(left.is_empty(), "old set dirs left: {:?}", left);
        }
    }

    #[test]
    fn source_slugs_are_readable_and_safe() {
        // Short URLs keep their readable slug verbatim — these are the cache
        // dirs already on disk, and renaming them would force a re-download.
        assert_eq!(
            source_slug("github:tidalcycles/uzu-drumkit"),
            "tidalcycles-uzu-drumkit"
        );
        assert_eq!(
            source_slug("github:tidalcycles/Dirt-Samples/master"),
            "tidalcycles-dirt-samples-master"
        );
        assert_eq!(source_slug("github:yaxu/mrid"), "yaxu-mrid");
        assert!(!source_slug("///").is_empty());
    }

    /// The dough-samples sources differ only past the 48-character cap, so a
    /// bare truncation mapped all three onto one cache directory. `is_ready`
    /// then found whichever manifest had been downloaded first and reported the
    /// others as downloaded too — activating `drum-machines` loaded piano, and
    /// the set appeared to contain a single `piano` bank and no drum machines.
    #[test]
    fn sources_sharing_a_path_get_distinct_cache_dirs() {
        const BASE: &str = "https://raw.githubusercontent.com/felixroos/dough-samples/main";
        let piano = source_slug(&format!("{BASE}/piano.json"));
        let machines = source_slug(&format!("{BASE}/tidal-drum-machines.json"));
        let vcsl = source_slug(&format!("{BASE}/vcsl.json"));

        assert_ne!(piano, machines, "piano and drum machines collided");
        assert_ne!(piano, vcsl, "piano and VCSL collided");
        assert_ne!(machines, vcsl, "drum machines and VCSL collided");

        for slug in [&piano, &machines, &vcsl] {
            assert!(slug.len() <= SLUG_MAX, "{slug} exceeds the cap");
            assert!(
                slug.starts_with("raw-githubusercontent-com-felixroos"),
                "{slug} lost its readable head"
            );
            assert!(
                slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "{slug} is not filesystem-safe"
            );
        }

        // Stable across calls, or every launch would re-download.
        assert_eq!(
            machines,
            source_slug(&format!("{BASE}/tidal-drum-machines.json"))
        );
    }
}
