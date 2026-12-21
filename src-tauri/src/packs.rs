//! Packs under `{library_root}/Packs/`: a directory with `pack.json` and
//! some of: sample `banks` (audio under relative paths, plus a license
//! file), `viz` folders (built visualizer packs, see ui/src/viz/pack-loader.ts),
//! `songs` and `shows`. Enabled sample packs are listed in `Packs/enabled.json`
//! and loaded at startup by the frontend (same decode path as "Load Sample
//! Folder…"); viz packs load at startup too, from `list_viz_packs`.

use crate::library;
use crate::sounds::{DEFAULT_DRUMS, MACHINE_KITS, PERCUSSION};
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use tauri::State;

pub const PACKS_DIR: &str = "Packs";
const ENABLED_FILE: &str = "enabled.json";
const TRUSTED_VIZ_FILE: &str = "trusted-viz-packs.json";
const UNBUILT_VIZ_SENTINEL: &str = "unbuilt";
const MAX_SHOW_PACK_ANCESTORS: usize = 3;
pub(crate) const MANIFEST: &str = "pack.json";

// --- on-disk shapes -------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackManifest {
    pub schema: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// SPDX identifier (preferred).
    #[serde(default, alias = "license")]
    pub spdx: String,
    /// Required when the pack has sample banks.
    #[serde(default)]
    pub license_file: String,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub banks: Vec<PackBank>,
    /// Visualizer packs, as folders relative to the pack, each with its own `pack.json` and `dist/index.js`.
    #[serde(default)]
    pub viz: Vec<String>,
    #[serde(default)]
    pub songs: Vec<String>,
    #[serde(default)]
    pub shows: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackBank {
    pub name: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct EnabledFile {
    #[serde(default)]
    pub(crate) enabled: Vec<String>,
}

// --- IPC shapes -----------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct PackSummary {
    pub id: String,
    pub name: String,
    pub version: String,
    pub spdx: String,
    pub description: String,
    pub tags: Vec<String>,
    pub banks: Vec<PackBankSummary>,
    pub viz: Vec<VizEntry>,
    pub songs: Vec<String>,
    pub shows: Vec<String>,
    pub enabled: bool,
    pub viz_trusted: bool,
    pub path: String,
}

/// One bank of an installed pack, with absolute file paths.
///
/// Carries files (not just the name) so the Sound Browser can show sample
/// counts and audition a pack that is installed but not enabled — a disabled
/// pack would otherwise be the one place in the browser with no counts.
/// Unlike [`resolve_load`] this does not skip core-name collisions: the browser
/// wants to show a shadowed bank, flagged, rather than pretend it is absent.
#[derive(Debug, Clone, Serialize)]
pub struct PackBankSummary {
    pub name: String,
    pub files: Vec<String>,
}

/// Absolute paths ready for `read_audio_file` + frontend decode.
#[derive(Debug, Clone, Serialize)]
pub struct PackLoadBank {
    pub name: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PackLoadResult {
    pub id: String,
    pub banks: Vec<PackLoadBank>,
    /// Banks skipped because the name collides with a core bank.
    pub skipped: Vec<String>,
}

// --- filesystem helpers ---------------------------------------------------

pub fn packs_root(library_root: &Path) -> PathBuf {
    library_root.join(PACKS_DIR)
}

/// Ensure `Packs/` exists on disk (only called when installing packs or opening
/// the Packs folder).
pub fn ensure_packs_dir(library_root: &Path) -> Result<(), String> {
    let root = packs_root(library_root);
    fs::create_dir_all(&root).map_err(|e| format!("create {}: {e}", root.display()))
}

pub(crate) fn read_enabled(packs: &Path) -> EnabledFile {
    crate::fs_util::read_json(&packs.join(ENABLED_FILE)).unwrap_or_default()
}

fn write_enabled(packs: &Path, enabled: &EnabledFile) -> Result<(), String> {
    let path = packs.join(ENABLED_FILE);
    crate::fs_util::write_json_atomic(&path, enabled)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

pub(crate) fn is_valid_pack_id(id: &str) -> bool {
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    if id.len() > 63 {
        return false;
    }
    id.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

pub(crate) fn is_valid_bank_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() && first != '_' {
        return false;
    }
    if name.len() > 31 {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Relative path with no `..` / absolute components.
pub(crate) fn safe_rel_path(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') {
        return Err(format!("invalid path: {rel}"));
    }
    let p = Path::new(rel);
    for c in p.components() {
        match c {
            Component::Normal(_) => {}
            Component::CurDir => {}
            _ => return Err(format!("invalid path: {rel}")),
        }
    }
    Ok(p.to_path_buf())
}

pub(crate) fn core_bank_names() -> HashSet<String> {
    let mut set: HashSet<String> = DEFAULT_DRUMS
        .iter()
        .chain(PERCUSSION.iter())
        .map(|s| (*s).to_string())
        .collect();
    for (machine, _, voices) in MACHINE_KITS {
        for v in *voices {
            set.insert(format!("{machine}_{v}"));
        }
    }
    set
}

/// Read and check a manifest wherever it sits (a staged import, say).
pub(crate) fn parse_manifest(dir: &Path) -> Result<PackManifest, String> {
    let path = dir.join(MANIFEST);
    let s = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let m: PackManifest =
        serde_json::from_str(&s).map_err(|e| format!("parse {}: {e}", path.display()))?;
    if m.schema != 1 {
        return Err(format!(
            "unsupported pack schema {} in {}",
            m.schema,
            path.display()
        ));
    }
    if !is_valid_pack_id(&m.id) {
        return Err(format!("invalid pack id {:?}", m.id));
    }
    if m.spdx.is_empty() {
        return Err(format!("pack {} missing spdx/license", m.id));
    }
    // Sample banks need a license file beside them; a pack of visualizers,
    // songs or shows carries its license in the manifest.
    if !m.banks.is_empty() && m.license_file.is_empty() {
        return Err(format!("pack {} missing license_file", m.id));
    }
    if m.banks.is_empty() && m.viz.is_empty() && m.songs.is_empty() && m.shows.is_empty() {
        return Err(format!("pack {} has no banks, viz, songs or shows", m.id));
    }
    for bank in &m.banks {
        if !is_valid_bank_name(&bank.name) {
            return Err(format!(
                "pack {} has invalid bank name {:?}",
                m.id, bank.name
            ));
        }
        if bank.files.is_empty() {
            return Err(format!("pack {} bank {} has no files", m.id, bank.name));
        }
    }
    Ok(m)
}

/// An installed pack's manifest: its folder must be named after its id.
fn load_manifest(dir: &Path) -> Result<PackManifest, String> {
    let m = parse_manifest(dir)?;
    let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if dir_name != m.id {
        return Err(format!(
            "pack id {:?} does not match folder name {:?}",
            m.id, dir_name
        ));
    }
    Ok(m)
}

/// A pack's visualizer folders, as the loader sees them.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VizEntry {
    pub id: String,
    pub dir: String,
    /// `dist/index.js` exists.
    pub built: bool,
    pub modes: Vec<String>,
    pub palettes: Vec<String>,
    pub sdk: Option<String>,
}

pub(crate) fn viz_entries(dir: &Path, m: &PackManifest) -> Vec<VizEntry> {
    let strings = |v: Option<&serde_json::Value>| -> Vec<String> {
        v.and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut out = Vec::new();
    for rel in &m.viz {
        let Ok(rel_path) = safe_rel_path(rel) else {
            tracing::warn!("pack {}: viz path {rel:?} is not a relative path", m.id);
            continue;
        };
        let viz_dir = dir.join(rel_path);
        if !crate::library::within(dir, &viz_dir) {
            tracing::warn!("pack {}: viz path {rel:?} escapes pack directory", m.id);
            continue;
        }
        let json = fs::read_to_string(viz_dir.join(MANIFEST))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
        let Some(json) = json else {
            tracing::warn!(
                "pack {}: {} has no readable pack.json",
                m.id,
                viz_dir.display()
            );
            continue;
        };
        let entry_js = viz_dir.join("dist").join("index.js");
        let built = entry_js.is_file() && crate::library::within(dir, &entry_js);
        out.push(VizEntry {
            id: json
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(rel)
                .to_string(),
            dir: viz_dir.to_string_lossy().into_owned(),
            built,
            modes: strings(json.get("modes")),
            palettes: strings(json.get("palettes")),
            sdk: json.get("sdk").and_then(|v| v.as_str()).map(str::to_string),
        });
    }
    out
}

/// Content digest over every built `viz/*/dist/index.js` entry in deterministic
/// sorted order. Returns `None` when `m.viz` is empty, or an unmatchable
/// sentinel when any declared visualizer entry is missing or unbuilt.
pub(crate) fn pack_viz_digest(dir: &Path, m: &PackManifest) -> Option<String> {
    if m.viz.is_empty() {
        return None;
    }
    let mut entries = viz_entries(dir, m);
    if entries.len() != m.viz.len() || entries.iter().any(|v| !v.built) {
        return Some(UNBUILT_VIZ_SENTINEL.to_string());
    }
    entries.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.dir.cmp(&b.dir)));
    let mut hasher = Sha256::new();
    for entry in &entries {
        let js_path = Path::new(&entry.dir).join("dist").join("index.js");
        if !library::within(dir, &js_path) {
            return Some(UNBUILT_VIZ_SENTINEL.to_string());
        }
        let Ok(bytes) = fs::read(&js_path) else {
            return Some(UNBUILT_VIZ_SENTINEL.to_string());
        };
        hasher.update((entry.id.len() as u64).to_le_bytes());
        hasher.update(entry.id.as_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    let digest = hasher.finalize();
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn read_trusted_viz(app_data_dir: &Path) -> BTreeMap<String, String> {
    crate::fs_util::read_json(&app_data_dir.join(TRUSTED_VIZ_FILE)).unwrap_or_default()
}

pub(crate) fn is_viz_trusted(app_data_dir: Option<&Path>, dir: &Path, m: &PackManifest) -> bool {
    if m.viz.is_empty() {
        return true;
    }
    let Some(app_data_dir) = app_data_dir else {
        return false;
    };
    let Some(digest) = pack_viz_digest(dir, m) else {
        return true;
    };
    if digest == UNBUILT_VIZ_SENTINEL {
        return false;
    }
    read_trusted_viz(app_data_dir)
        .get(&m.id)
        .is_some_and(|recorded| recorded == &digest)
}

pub(crate) fn record_viz_trust(
    app_data_dir: Option<&Path>,
    dir: &Path,
    m: &PackManifest,
) -> Result<(), String> {
    if m.viz.is_empty() {
        return Ok(());
    }
    let app_data_dir = app_data_dir.ok_or_else(|| "app data dir not initialized".to_string())?;
    let Some(digest) = pack_viz_digest(dir, m) else {
        return Ok(());
    };
    if digest == UNBUILT_VIZ_SENTINEL {
        return Err(format!(
            "Visualizer pack '{}' is not built (missing dist/index.js).",
            m.id
        ));
    }
    let mut trusted = read_trusted_viz(app_data_dir);
    trusted.insert(m.id.clone(), digest);
    let path = app_data_dir.join(TRUSTED_VIZ_FILE);
    crate::fs_util::write_json_atomic(&path, &trusted)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// Find the pack enclosing `show` by walking at most 3 parent directories above
/// `show` (for example `<pack>/shows/sub/foo.show.toml`), refusing filesystem
/// roots and verifying `library::within(pack_dir, show)`.
pub(crate) fn find_show_pack(show: &Path) -> Result<Option<(PathBuf, PackManifest)>, String> {
    let mut dir = show.parent();
    for _ in 0..MAX_SHOW_PACK_ANCESTORS {
        let Some(d) = dir else { break };
        if d.parent().is_none() {
            break;
        }
        if d.join(MANIFEST).is_file() {
            if !library::within(d, show) {
                return Ok(None);
            }
            return Ok(Some((d.to_path_buf(), parse_manifest(d)?)));
        }
        dir = d.parent();
    }
    Ok(None)
}

/// Copy a folder, skipping dot files and symlinks. Returns files and bytes copied.
pub(crate) fn copy_dir_all(src: &Path, dest: &Path) -> Result<(usize, u64), String> {
    copy_dir_bounded(src, dest, 0)
}

fn copy_dir_bounded(src: &Path, dest: &Path, depth: usize) -> Result<(usize, u64), String> {
    const MAX_DEPTH: usize = 32;
    if depth > MAX_DEPTH {
        return Err(format!("directory nesting exceeds {MAX_DEPTH} levels"));
    }
    fs::create_dir_all(dest).map_err(|e| format!("create {}: {e}", dest.display()))?;
    let mut files = 0usize;
    let mut bytes = 0u64;
    let rd = fs::read_dir(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("read {}: {e}", src.display()))?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let from = entry.path();
        let to = dest.join(&name);
        if ft.is_dir() {
            let (f, b) = copy_dir_bounded(&from, &to, depth + 1)?;
            files += f;
            bytes += b;
        } else if ft.is_file() {
            bytes += fs::copy(&from, &to)
                .map_err(|e| format!("copy {} → {}: {e}", from.display(), to.display()))?;
            files += 1;
        }
    }
    Ok((files, bytes))
}

fn validate_for_enable(dir: &Path, m: &PackManifest) -> Result<(), String> {
    if !m.banks.is_empty() {
        let lic = safe_rel_path(&m.license_file)?;
        let lic_path = dir.join(&lic);
        if !lic_path.is_file() {
            return Err(format!(
                "pack {} missing license file {}",
                m.id, m.license_file
            ));
        }
        if !library::within(dir, &lic_path) {
            return Err(format!("pack {} license_file escapes pack dir", m.id));
        }
    }
    for bank in &m.banks {
        for f in &bank.files {
            let rel = safe_rel_path(f)?;
            let abs = dir.join(&rel);
            if !abs.is_file() {
                return Err(format!("pack {} missing file {}", m.id, f));
            }
            if !library::within(dir, &abs) {
                return Err(format!("pack {} file escapes pack dir: {f}", m.id));
            }
        }
    }
    Ok(())
}

pub(crate) fn scan_installed(packs: &Path) -> Vec<(PathBuf, PackManifest)> {
    let Ok(rd) = fs::read_dir(packs) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if !path.join(MANIFEST).is_file() {
            continue;
        }
        match load_manifest(&path) {
            Ok(m) => out.push((path, m)),
            Err(e) => tracing::warn!("skip pack at {}: {e}", path.display()),
        }
    }
    out.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    out
}

/// The enabled packs' sample banks as strudel manifests for offline renders,
/// one file per pack under `dir` (bank name → absolute paths). They are the
/// banks live playback loads, checked the same way; a pack that fails is
/// skipped with a warning.
pub(crate) fn bank_manifests(library_root: &Path, dir: &Path) -> Vec<PathBuf> {
    let root = packs_root(library_root);
    let enabled = read_enabled(&root).enabled;
    scan_installed(&root)
        .into_iter()
        .filter(|(_, m)| enabled.contains(&m.id))
        .filter_map(|(pack_dir, m)| bank_manifest(&pack_dir, &m, dir))
        .collect()
}

/// One pack's banks as a strudel manifest under `dir`, or None when it has none.
pub(crate) fn bank_manifest(pack_dir: &Path, m: &PackManifest, dir: &Path) -> Option<PathBuf> {
    if m.banks.is_empty() {
        return None;
    }
    let load = resolve_load(pack_dir, m)
        .map_err(|e| tracing::warn!("pack {}: banks left out of renders: {e}", m.id))
        .ok()?;
    let manifest: serde_json::Map<String, serde_json::Value> = load
        .banks
        .into_iter()
        .map(|b| (b.name, b.files.into()))
        .collect();
    let path = dir.join(format!("{}.strudel.json", m.id));
    fs::create_dir_all(dir)
        .and_then(|()| fs::write(&path, serde_json::Value::Object(manifest).to_string()))
        .map_err(|e| tracing::warn!("pack {}: write {}: {e}", m.id, path.display()))
        .ok()?;
    Some(path)
}

fn resolve_load(dir: &Path, m: &PackManifest) -> Result<PackLoadResult, String> {
    validate_for_enable(dir, m)?;
    let core = core_bank_names();
    let mut banks = Vec::new();
    let mut skipped = Vec::new();
    for bank in &m.banks {
        if core.contains(&bank.name) {
            skipped.push(bank.name.clone());
            continue;
        }
        let mut files = Vec::with_capacity(bank.files.len());
        for f in &bank.files {
            let rel = safe_rel_path(f)?;
            files.push(dir.join(rel).to_string_lossy().into_owned());
        }
        banks.push(PackLoadBank {
            name: bank.name.clone(),
            files,
        });
    }
    if banks.is_empty() {
        return Err(format!(
            "pack {} has no loadable banks (all names collide with core, or empty)",
            m.id
        ));
    }
    Ok(PackLoadResult {
        id: m.id.clone(),
        banks,
        skipped,
    })
}

// --- commands -------------------------------------------------------------

pub(crate) fn list_packs_inner(state: &AppState) -> Result<Vec<PackSummary>, String> {
    let packs = packs_root(&state.library_root());
    let enabled: HashSet<String> = read_enabled(&packs).enabled.into_iter().collect();
    let mut out = Vec::new();
    let app_data = state.app_data_dir();
    for (dir, m) in scan_installed(&packs) {
        let viz = viz_entries(&dir, &m);
        let viz_trusted = is_viz_trusted(app_data.as_deref(), &dir, &m);
        out.push(PackSummary {
            id: m.id.clone(),
            name: m.name,
            version: m.version,
            spdx: m.spdx,
            description: m.description,
            tags: m.tags,
            banks: m
                .banks
                .iter()
                .map(|b| PackBankSummary {
                    name: b.name.clone(),
                    files: b
                        .files
                        .iter()
                        // A malformed relative path drops that file rather than
                        // blanking the whole listing — one bad pack must not
                        // make the manager look empty.
                        .filter_map(|f| safe_rel_path(f).ok())
                        .map(|rel| dir.join(rel).to_string_lossy().into_owned())
                        .collect(),
                })
                .collect(),
            viz,
            songs: m.songs,
            shows: m.shows,
            enabled: enabled.contains(&m.id),
            viz_trusted,
            path: dir.to_string_lossy().into_owned(),
        });
    }
    Ok(out)
}

#[tauri::command]
pub fn list_packs(state: State<'_, AppState>) -> Result<Vec<PackSummary>, String> {
    list_packs_inner(&state)
}

#[tauri::command]
pub fn enable_pack(
    id: String,
    trust_viz: Option<bool>,
    state: State<'_, AppState>,
) -> Result<PackLoadResult, String> {
    if !is_valid_pack_id(&id) {
        return Err(format!("invalid pack id {id:?}"));
    }
    let packs = packs_root(&state.library_root());
    enable_pack_with_trust(&packs, &id, trust_viz, state.app_data_dir().as_deref())
}

#[tauri::command]
pub fn disable_pack(id: String, state: State<'_, AppState>) -> Result<(), String> {
    if !is_valid_pack_id(&id) {
        return Err(format!("invalid pack id {id:?}"));
    }
    let packs = packs_root(&state.library_root());
    let mut en = read_enabled(&packs);
    let before = en.enabled.len();
    en.enabled.retain(|e| e != &id);
    if en.enabled.len() != before {
        write_enabled(&packs, &en)?;
    }
    Ok(())
}

pub(crate) fn load_enabled_packs_inner(state: &AppState) -> Result<Vec<PackLoadResult>, String> {
    let packs = packs_root(&state.library_root());
    let en = read_enabled(&packs);
    let mut out = Vec::new();
    for id in &en.enabled {
        if !is_valid_pack_id(id) {
            tracing::warn!("enabled.json has invalid id {id:?}, skipping");
            continue;
        }
        let dir = packs.join(id);
        if !dir.is_dir() {
            tracing::warn!("enabled pack {id} is not installed, skipping");
            continue;
        }
        match load_manifest(&dir) {
            Ok(m) if m.banks.is_empty() => {}
            Ok(m) => match resolve_load(&dir, &m) {
                Ok(r) => out.push(r),
                Err(e) => tracing::warn!("enabled pack {id}: {e}"),
            },
            Err(e) => tracing::warn!("enabled pack {id}: {e}"),
        }
    }
    Ok(out)
}

/// Resolve every enabled pack for the frontend to decode.
#[tauri::command]
pub fn load_enabled_packs(state: State<'_, AppState>) -> Result<Vec<PackLoadResult>, String> {
    load_enabled_packs_inner(&state)
}

#[tauri::command]
pub fn packs_dir(state: State<'_, AppState>) -> Result<String, String> {
    let lib = state.library_root();
    ensure_packs_dir(&lib)?;
    Ok(packs_root(&lib).to_string_lossy().into_owned())
}

// --- install from folder --------------------------------------------------

/// Cap on files copied during install (Dirt-scale libraries are fine; multi-GB
/// dumps should be thinned first).
pub(crate) const MAX_INSTALL_FILES: usize = 8_000;
pub(crate) const MAX_INSTALL_BYTES: u64 = 768 * 1024 * 1024; // 768 MB

#[derive(Debug, Clone, Serialize)]
pub struct PackInstallResult {
    pub id: String,
    pub name: String,
    pub path: String,
    pub banks: Vec<String>,
    /// Banks renamed because the original name collides with a core bank.
    pub renamed: Vec<PackBankRename>,
    pub file_count: usize,
    pub bytes: u64,
    /// Present when `enable` was true and load succeeded.
    pub load: Option<PackLoadResult>,
    /// Visualizer pack ids the pack carries.
    pub viz: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PackBankRename {
    pub from: String,
    pub to: String,
}

/// Derive a pack id from a folder name: lowercase, runs of non-alnum → `-`.
pub(crate) fn pack_id_from_folder_name(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > 63 {
        out.truncate(63);
        while out.ends_with('-') {
            out.pop();
        }
    }
    if out.is_empty() {
        "pack".into()
    } else if is_valid_pack_id(&out) {
        out
    } else {
        // leading digit is ok; leading dash shouldn't happen
        format!("p-{out}")
    }
}

/// Clip `base` so `base_<suffix>` fits in 31 chars, trimming any trailing `_`
/// left by the cut before appending the `_<suffix>` tag.
fn clip_with_suffix(base: &str, suffix: &str) -> String {
    let tag = format!("_{suffix}");
    let keep = 31usize.saturating_sub(tag.len()).max(1);
    let mut s: String = base.chars().take(keep).collect();
    while s.ends_with('_') {
        s.pop();
    }
    s.push_str(&tag);
    s.chars().take(31).collect()
}

/// If `name` collides with a core bank, append `_{pack_id}` (clipped to 31).
/// Bank tokens are `[a-z0-9_]` only — pack id hyphens become underscores.
pub(crate) fn bank_name_for_pack(
    name: &str,
    pack_id: &str,
    core: &HashSet<String>,
    used: &mut HashSet<String>,
) -> (String, Option<PackBankRename>) {
    let id_suffix: String = pack_id
        .chars()
        .map(|c| if c == '-' { '_' } else { c })
        .collect();
    let candidate = if core.contains(name) {
        clip_with_suffix(name, &id_suffix)
    } else {
        name.to_string()
    };

    let mut final_name = candidate.clone();
    let mut n = 2u32;
    while !used.insert(final_name.clone()) {
        final_name = clip_with_suffix(&candidate, &n.to_string());
        n += 1;
    }

    let rename = if final_name != name {
        Some(PackBankRename {
            from: name.to_string(),
            to: final_name.clone(),
        })
    } else {
        None
    };
    (final_name, rename)
}

pub(crate) fn copy_file(src: &Path, dest: &Path) -> Result<u64, String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    fs::copy(src, dest).map_err(|e| format!("copy {} → {}: {e}", src.display(), dest.display()))
}
pub(crate) fn enable_pack_with_trust(
    packs: &Path,
    id: &str,
    trust_viz: Option<bool>,
    app_data_dir: Option<&Path>,
) -> Result<PackLoadResult, String> {
    let dir = packs.join(id);
    if !dir.is_dir() {
        return Err(format!("pack not installed: {id}"));
    }
    let m = load_manifest(&dir)?;
    if !m.viz.is_empty() {
        if trust_viz == Some(true) {
            record_viz_trust(app_data_dir, &dir, &m)?;
        } else if !is_viz_trusted(app_data_dir, &dir, &m) {
            return Err(
                "Visualizer pack contains executable code and requires explicit confirmation."
                    .into(),
            );
        }
    }
    enable_pack_manifest(packs, id, &dir, &m)
}

pub(crate) fn enable_pack_inner(packs: &Path, id: &str) -> Result<PackLoadResult, String> {
    let dir = packs.join(id);
    if !dir.is_dir() {
        return Err(format!("pack not installed: {id}"));
    }
    let m = load_manifest(&dir)?;
    enable_pack_manifest(packs, id, &dir, &m)
}

fn enable_pack_manifest(
    packs: &Path,
    id: &str,
    dir: &Path,
    m: &PackManifest,
) -> Result<PackLoadResult, String> {
    // A pack without sample banks enables as a unit of visualizers, songs and shows.
    let load = if m.banks.is_empty() {
        PackLoadResult {
            id: id.to_string(),
            banks: Vec::new(),
            skipped: Vec::new(),
        }
    } else {
        resolve_load(dir, m)?
    };
    let mut en = read_enabled(packs);
    if !en.enabled.iter().any(|e| e == id) {
        en.enabled.push(id.to_string());
        en.enabled.sort();
        write_enabled(packs, &en)?;
    }
    Ok(load)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_pack(root: &Path, id: &str, spdx: &str, bank: &str, files: &[&str]) {
        let dir = root.join(id);
        fs::create_dir_all(dir.join("banks").join(bank)).unwrap();
        for (i, name) in files.iter().enumerate() {
            let p = dir.join("banks").join(bank).join(name);
            let mut f = fs::File::create(&p).unwrap();
            // minimal valid-ish bytes; frontend decode not exercised here
            writeln!(f, "fake-wav-{i}").unwrap();
        }
        fs::write(dir.join("LICENSE"), "CC0\n").unwrap();
        let file_list: Vec<String> = files.iter().map(|n| format!("banks/{bank}/{n}")).collect();
        let banks_json = serde_json::json!([{
            "name": bank,
            "files": file_list,
        }]);
        let manifest = serde_json::json!({
            "schema": 1,
            "id": id,
            "name": id,
            "version": "1.0.0",
            "spdx": spdx,
            "license_file": "LICENSE",
            "banks": banks_json,
        });
        fs::write(
            dir.join("pack.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn pack_id_rules() {
        assert!(is_valid_pack_id("flbass-full"));
        assert!(is_valid_pack_id("a"));
        assert!(!is_valid_pack_id(""));
        assert!(!is_valid_pack_id("Bad"));
        assert!(!is_valid_pack_id("../x"));
    }

    #[test]
    fn rejects_path_traversal() {
        assert!(safe_rel_path("../etc/passwd").is_err());
        assert!(safe_rel_path("/abs").is_err());
        assert!(safe_rel_path("banks/ok.wav").is_ok());
    }

    #[test]
    fn a_content_pack_parses_and_enables_without_banks() {
        let tmp = tempfile::tempdir().unwrap();
        let packs = tmp.path();
        let dir = packs.join("halloween");
        fs::create_dir_all(dir.join("viz/halloween-8bit/dist")).unwrap();
        fs::write(dir.join("pack.json"), r#"{
            "schema": 1, "id": "halloween", "name": "Halloween", "version": "0.1.0",
            "authors": ["NaderLabs"], "license": "AGPL-3.0-or-later",
            "viz": ["viz/halloween-8bit"], "songs": ["songs/a.strudel"], "shows": ["shows/a.show.toml"]
        }"#).unwrap();
        fs::write(dir.join("viz/halloween-8bit/pack.json"), r#"{"id": "naderlabs/halloween-8bit", "modes": ["graveyard"], "palettes": ["pumpkin"], "sdk": "^1"}"#).unwrap();
        fs::write(
            dir.join("viz/halloween-8bit/dist/index.js"),
            "export default {}",
        )
        .unwrap();

        let m = load_manifest(&dir).expect("a pack without banks or a license file is valid");
        assert!(m.banks.is_empty());
        assert_eq!(m.viz, vec!["viz/halloween-8bit"]);
        let viz = viz_entries(&dir, &m);
        assert_eq!(viz.len(), 1);
        assert_eq!(viz[0].id, "naderlabs/halloween-8bit");
        assert!(viz[0].built);
        assert_eq!(viz[0].modes, vec!["graveyard"]);
        assert_eq!(viz[0].sdk.as_deref(), Some("^1"));

        let load = enable_pack_inner(packs, "halloween").expect("enables with no banks");
        assert!(load.banks.is_empty());
        assert_eq!(read_enabled(packs).enabled, vec!["halloween"]);

        // A pack with nothing in it is refused.
        let empty = packs.join("empty");
        fs::create_dir_all(&empty).unwrap();
        fs::write(
            empty.join("pack.json"),
            r#"{"schema": 1, "id": "empty", "name": "E", "version": "1", "license": "MIT"}"#,
        )
        .unwrap();
        assert!(
            load_manifest(&empty)
                .unwrap_err()
                .contains("no banks, viz, songs or shows")
        );
    }

    #[test]
    fn load_and_enable_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("cycletron_packs_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        write_pack(
            &tmp,
            "demo-pack",
            "CC0-1.0",
            "demo_pluck",
            &["a.wav", "b.wav"],
        );

        let m = load_manifest(&tmp.join("demo-pack")).unwrap();
        assert_eq!(m.id, "demo-pack");
        let load = resolve_load(&tmp.join("demo-pack"), &m).unwrap();
        assert_eq!(load.banks.len(), 1);
        assert_eq!(load.banks[0].name, "demo_pluck");
        assert_eq!(load.banks[0].files.len(), 2);
        assert!(load.skipped.is_empty());

        let mut en = EnabledFile::default();
        en.enabled.push("demo-pack".into());
        write_enabled(&tmp, &en).unwrap();
        let en2 = read_enabled(&tmp);
        assert_eq!(en2.enabled, vec!["demo-pack".to_string()]);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn skips_core_bank_collision() {
        let tmp = std::env::temp_dir().join(format!("cycletron_packs_core_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        // `bd` is a core drum bank
        write_pack(&tmp, "bad-drums", "CC0-1.0", "bd", &["x.wav"]);
        let m = load_manifest(&tmp.join("bad-drums")).unwrap();
        let err = resolve_load(&tmp.join("bad-drums"), &m).unwrap_err();
        assert!(err.contains("no loadable banks"), "{err}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn id_must_match_folder() {
        let tmp = std::env::temp_dir().join(format!("cycletron_packs_id_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let dir = tmp.join("folder-a");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("LICENSE"), "x").unwrap();
        fs::write(
            dir.join("pack.json"),
            r#"{
              "schema": 1,
              "id": "folder-b",
              "name": "x",
              "version": "1.0.0",
              "spdx": "CC0-1.0",
              "license_file": "LICENSE",
              "banks": [{"name": "z", "files": ["LICENSE"]}]
            }"#,
        )
        .unwrap();
        let err = load_manifest(&dir).unwrap_err();
        assert!(err.contains("does not match"), "{err}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pack_id_from_folder() {
        assert_eq!(pack_id_from_folder_name("Dirt-Samples"), "dirt-samples");
        assert_eq!(pack_id_from_folder_name("  My Pack  "), "my-pack");
        assert_eq!(pack_id_from_folder_name("!!!"), "pack");
    }

    #[test]
    fn bank_rename_avoids_core() {
        let core = core_bank_names();
        let mut used = HashSet::new();
        let (n, r) = bank_name_for_pack("bd", "dirt", &core, &mut used);
        assert_eq!(n, "bd_dirt");
        assert_eq!(r.unwrap().from, "bd");
        // Non-core bank names are kept as-is.
        let (n2, r2) = bank_name_for_pack("zap", "dirt", &core, &mut used);
        assert_eq!(n2, "zap");
        assert!(r2.is_none());
    }

    #[test]
    fn install_from_folder_copies() {
        let pid = std::process::id();
        let src = std::env::temp_dir().join(format!("cycletron_install_src_{pid}"));
        let lib = std::env::temp_dir().join(format!("cycletron_install_lib_{pid}"));
        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&lib);
        fs::create_dir_all(src.join("pluck")).unwrap();
        fs::create_dir_all(src.join("bd")).unwrap(); // core collision
        fs::write(src.join("pluck").join("a.wav"), b"RIFF....").unwrap();
        fs::write(src.join("bd").join("k.wav"), b"RIFF....").unwrap();

        let packs = packs_root(&lib);
        ensure_packs_dir(&lib).unwrap();

        // Inline the install body without AppState: exercise helpers.
        let (_, scanned) = crate::sounds::scan_folder_banks_detailed(&src).unwrap();
        assert_eq!(scanned.len(), 2);

        let pack_id = pack_id_from_folder_name("My-Sounds");
        assert_eq!(pack_id, "my-sounds");
        let dest = packs.join(&pack_id);
        fs::create_dir_all(&dest).unwrap();

        let core = core_bank_names();
        let mut used = HashSet::new();
        let mut manifest_banks = Vec::new();
        let mut renames = Vec::new();
        for bank in scanned {
            let (bank_name, rename) = bank_name_for_pack(&bank.name, &pack_id, &core, &mut used);
            if let Some(r) = rename {
                renames.push(r);
            }
            let mut rels = Vec::new();
            for (i, f) in bank.files.iter().enumerate() {
                let rel = format!("banks/{bank_name}/{i:03}.wav");
                copy_file(f, &dest.join(&rel)).unwrap();
                rels.push(rel);
            }
            manifest_banks.push(PackBank {
                name: bank_name,
                files: rels,
            });
        }
        assert!(
            renames
                .iter()
                .any(|r| r.from == "bd" && r.to == "bd_my_sounds")
        );
        fs::write(dest.join("LICENSE"), "user\n").unwrap();
        let manifest = PackManifest {
            schema: 1,
            id: pack_id.clone(),
            name: "My Sounds".into(),
            version: "1.0.0".into(),
            description: String::new(),
            spdx: "LicenseRef-UserProvided".into(),
            license_file: "LICENSE".into(),
            authors: vec![],
            source: None,
            tags: vec![],
            banks: manifest_banks,
            viz: Vec::new(),
            songs: Vec::new(),
            shows: Vec::new(),
        };
        fs::write(
            dest.join("pack.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let load = enable_pack_inner(&packs, &pack_id).unwrap();
        assert!(load.banks.iter().any(|b| b.name == "pluck"));
        assert!(load.banks.iter().any(|b| b.name == "bd_my_sounds"));
        assert!(load.skipped.is_empty());

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn viz_trust_hashes_built_js_and_invalidates_on_modification() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("app_data");
        let packs = tmp.path().join("Packs");
        fs::create_dir_all(&data_dir).unwrap();
        let dir = packs.join("neon-viz");
        fs::create_dir_all(dir.join("viz/glow/dist")).unwrap();
        fs::write(
            dir.join("pack.json"),
            r#"{
                "schema": 1, "id": "neon-viz", "name": "Neon Viz", "version": "0.1.0",
                "license": "MIT", "viz": ["viz/glow"]
            }"#,
        )
        .unwrap();
        fs::write(
            dir.join("viz/glow/pack.json"),
            r#"{"id": "demo/glow", "modes": ["glow"]}"#,
        )
        .unwrap();
        let js = dir.join("viz/glow/dist/index.js");
        fs::write(&js, "export default { version: 1 };").unwrap();

        let m = load_manifest(&dir).unwrap();
        assert!(!is_viz_trusted(Some(&data_dir), &dir, &m));

        // Enabling without trust_viz = Some(true) is refused.
        let err = enable_pack_with_trust(&packs, "neon-viz", None, Some(&data_dir)).unwrap_err();
        assert!(err.contains("requires explicit confirmation"), "{err}");
        assert!(read_enabled(&packs).enabled.is_empty());

        // Enabling with trust_viz = Some(true) records the SHA-256 digest and enables.
        enable_pack_with_trust(&packs, "neon-viz", Some(true), Some(&data_dir)).unwrap();
        assert!(is_viz_trusted(Some(&data_dir), &dir, &m));

        // Re-enabling an unmodified pack does not require re-confirming.
        enable_pack_with_trust(&packs, "neon-viz", None, Some(&data_dir)).unwrap();

        // Mutating dist/index.js changes the digest and revokes trust.
        fs::write(&js, "export default { version: 2, pwn: true };").unwrap();
        assert!(!is_viz_trusted(Some(&data_dir), &dir, &m));
        let err2 = enable_pack_with_trust(&packs, "neon-viz", None, Some(&data_dir)).unwrap_err();
        assert!(err2.contains("requires explicit confirmation"), "{err2}");
    }

    #[test]
    fn find_show_pack_bounds_ancestor_walk_to_three_levels() {
        let tmp = tempfile::tempdir().unwrap();
        let pack = tmp.path().join("my-pack");
        fs::create_dir_all(pack.join("shows/sub/deep")).unwrap();
        fs::write(
            pack.join("pack.json"),
            r#"{"schema": 1, "id": "my-pack", "name": "My Pack", "version": "0.1.0", "license": "MIT", "shows": ["shows/a.show.toml"]}"#,
        )
        .unwrap();

        let lvl2 = pack.join("shows/a.show.toml");
        let lvl3 = pack.join("shows/sub/b.show.toml");
        let lvl4 = pack.join("shows/sub/deep/c.show.toml");
        fs::write(&lvl2, "[show]\n").unwrap();
        fs::write(&lvl3, "[show]\n").unwrap();
        fs::write(&lvl4, "[show]\n").unwrap();

        assert_eq!(find_show_pack(&lvl2).unwrap().unwrap().1.id, "my-pack");
        assert_eq!(find_show_pack(&lvl3).unwrap().unwrap().1.id, "my-pack");
        assert!(
            find_show_pack(&lvl4).unwrap().is_none(),
            "4 levels above show must not match an ancestor pack.json"
        );
    }
}
