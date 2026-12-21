//! Importing a sample pack from a folder or a `.zip`, with a review step.
//!
//! Nothing is copied into the library until the user has seen and approved a
//! bank mapping. That step is not decoration: hardware sample packs ship flat,
//! with human filenames, and the difference between a playable kit and 300
//! junk bank names is a heuristic that has to be checked by eye. Previewing
//! also lets the user *hear* a staged file before committing to it, because the
//! staged files are real files on disk and `read_audio_file` takes any path.
//!
//! The flow is three commands: [`preview_pack_import`] stages and proposes,
//! [`commit_pack_import`] copies the approved mapping into `Packs/<id>/`, and
//! [`cancel_pack_import`] throws the staging away. [`sweep_import_temp`] runs at
//! startup, because nothing can legitimately be mid-import when the app boots.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};

use crate::library;
use crate::packs::{
    self, MANIFEST, MAX_INSTALL_BYTES, MAX_INSTALL_FILES, PackBank, PackBankRename,
    PackInstallResult, PackManifest,
};
use crate::sounds::{self, GroupStrategy};
use crate::state::AppState;

/// Staging lives in the app cache, not `env::temp_dir()`: it shares a volume
/// with the library on most setups, so the commit copy stays cheap, and it sits
/// next to the sample-set cache instead of inventing a second scratch location.
const IMPORT_DIR: &str = "pack-import";

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewFile {
    /// Absolute — the review UI auditions these through `read_audio_file`.
    pub path: String,
    /// Display label with a trailing bitrate-ish token trimmed off.
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposedBank {
    /// Final name, core-collision rename already applied.
    pub name: String,
    /// What the grouping derived before renaming.
    pub raw_name: String,
    pub collides_with_core: bool,
    pub files: Vec<PreviewFile>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackImportPreview {
    /// The staging directory's handle. Empty for an in-place folder import:
    /// nothing was extracted, so there is nothing to cancel.
    pub token: String,
    /// The original path, recorded in `pack.json` for provenance.
    pub source: String,
    /// Directory the proposed files live in.
    pub root: String,
    pub suggested_id: String,
    pub suggested_name: String,
    pub strategy: GroupStrategy,
    /// True when every top-level entry was a directory — already Strudel-shaped.
    pub folder_shaped: bool,
    pub file_count: usize,
    pub bytes: u64,
    /// Caps are reported up front rather than failing after a long copy.
    pub over_cap: bool,
    pub warnings: Vec<String>,
    pub banks: Vec<ProposedBank>,
    /// Set when the source is already a pack (it has a `pack.json`): it installs
    /// as is, and `banks` is empty.
    pub pack: Option<ReadyPack>,
}

/// A pack that arrives built: what the install dialog shows before copying.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadyPack {
    pub id: String,
    pub name: String,
    pub version: String,
    pub authors: Vec<String>,
    pub license: String,
    pub description: String,
    pub banks: Vec<String>,
    pub viz: Vec<packs::VizEntry>,
    pub songs: Vec<String>,
    pub shows: Vec<String>,
}

/// Install a ready pack previewed by `preview_pack_import`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallRequest {
    pub token: String,
    pub root: String,
    pub enable: Option<bool>,
    /// Swap out an installed pack of the same id. It keeps its enabled state.
    pub replace: Option<bool>,
}

/// The reviewed mapping, as approved in the import UI.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitRequest {
    /// Staging token from the preview; empty for an in-place folder import.
    pub token: String,
    /// Original zip or folder path, recorded in `pack.json` for provenance.
    pub source: String,
    /// Directory the bank file paths resolve against.
    pub root: String,
    pub id: String,
    pub name: Option<String>,
    pub banks: Vec<CommitBank>,
    pub enable: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct CommitBank {
    pub name: String,
    /// Absolute paths, in the order the user approved. Order is the `:n`.
    pub files: Vec<String>,
}

fn imports_root(app: &AppHandle) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_cache_dir()
        .map_err(|e| format!("no app cache dir: {e}"))?;
    Ok(base.join(IMPORT_DIR))
}

/// Resolve a caller-supplied token to its staging directory, refusing anything
/// that could escape the imports root.
fn stage_dir(app: &AppHandle, token: &str) -> Result<PathBuf, String> {
    if token.is_empty()
        || token.len() > 64
        || !token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("invalid import token {token:?}"));
    }
    let root = imports_root(app)?;
    let dir = root.join(token);
    if !library::within(&root, &dir) {
        return Err("import token escapes the imports directory".into());
    }
    Ok(dir)
}

fn new_token() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        TOKEN_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// Remove every staging directory. Called at startup: an import cannot span a
/// restart, so anything here is the residue of a crash or a force-quit.
pub fn sweep_import_temp(app: &AppHandle) {
    let Ok(root) = imports_root(app) else {
        return;
    };
    if root.exists()
        && let Err(e) = fs::remove_dir_all(&root)
    {
        tracing::warn!("could not sweep {}: {e}", root.display());
    }
}

/// Trim a trailing encoding tag (`-768kbps`, `_16bit`) for display only. Never
/// applied to the bank name, the file identity, or the sort order.
fn display_label(stem: &str) -> String {
    let trimmed = stem.trim_end_matches(|c: char| c.is_ascii_alphanumeric());
    let tail = &stem[trimmed.len()..];
    let lower = tail.to_ascii_lowercase();
    if lower.ends_with("kbps") || lower.ends_with("bit") || lower.ends_with("khz") {
        let cut = stem.len() - tail.len();
        let head = stem[..cut].trim_end_matches(['-', '_', ' ', '.']);
        if !head.is_empty() {
            return head.to_string();
        }
    }
    stem.to_string()
}

/// Extract the audio out of a zip into `stage`.
///
/// Everything here is a refusal rule rather than a best effort: a sample pack
/// is untrusted input that we are about to write to disk.
fn stage_zip(src: &Path, stage: &Path) -> Result<(usize, u64, Vec<String>), String> {
    let file = fs::File::open(src).map_err(|e| format!("open {}: {e}", src.display()))?;
    let mut zip = zip::ZipArchive::new(io::BufReader::new(file))
        .map_err(|e| format!("not a readable zip: {e}"))?;

    let mut warnings: Vec<String> = Vec::new();
    let mut symlinks = 0usize;
    let mut unsupported = 0usize;
    let mut unsafe_paths = 0usize;

    // A pack archive (pack.json at the root or one folder down) is staged
    // whole: its code, songs and shows are the point. Anything else is a bag
    // of samples, and only the audio comes out.
    let mut whole = false;
    for i in 0..zip.len() {
        let entry = zip
            .by_index_raw(i)
            .map_err(|e| format!("zip entry {i}: {e}"))?;
        if let Some(rel) = entry.enclosed_name()
            && rel.file_name().and_then(|n| n.to_str()) == Some(MANIFEST)
            && rel.components().count() <= 2
        {
            whole = true;
        }
    }
    let wanted = |rel: &Path| whole || sounds::is_audio(rel);
    let kind = if whole { "" } else { "audio " };

    // Declared sizes first: refuse a bomb before writing a single byte.
    let mut declared_files = 0usize;
    let mut declared_bytes = 0u64;
    for i in 0..zip.len() {
        let entry = zip
            .by_index_raw(i)
            .map_err(|e| format!("zip entry {i}: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let Some(rel) = entry.enclosed_name() else {
            unsafe_paths += 1;
            continue;
        };
        if !wanted(&rel) {
            continue;
        }
        declared_files += 1;
        declared_bytes = declared_bytes.saturating_add(entry.size());
    }
    if declared_files > MAX_INSTALL_FILES {
        return Err(format!(
            "archive holds {declared_files} {kind}files (limit {MAX_INSTALL_FILES}) — \
             import a subset instead"
        ));
    }
    if declared_bytes > MAX_INSTALL_BYTES {
        return Err(format!(
            "archive holds {} MB of {kind}files (limit {} MB) — import a subset instead",
            declared_bytes / (1024 * 1024),
            MAX_INSTALL_BYTES / (1024 * 1024)
        ));
    }

    fs::create_dir_all(stage).map_err(|e| format!("create {}: {e}", stage.display()))?;

    let mut files = 0usize;
    let mut bytes = 0u64;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).map_err(|e| format!("zip entry {i}: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        // enclosed_name() is the zip-slip guard: it rejects absolute paths,
        // parent traversal and drive prefixes.
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        // Never follow or recreate a symlink out of an archive.
        if entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000) {
            symlinks += 1;
            continue;
        }
        if rel
            .components()
            .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
            || rel.starts_with("__MACOSX")
        {
            continue;
        }
        if !wanted(&rel) {
            continue;
        }

        let abs = stage.join(&rel);
        if !library::within(stage, &abs) {
            unsafe_paths += 1;
            continue;
        }
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }

        // Cap while writing too: a central directory can lie about sizes.
        let remaining = MAX_INSTALL_BYTES.saturating_sub(bytes);
        let mut out =
            fs::File::create(&abs).map_err(|e| format!("write {}: {e}", abs.display()))?;
        let written = match io::copy(&mut entry.take(remaining + 1), &mut out) {
            Ok(n) => n,
            Err(e) => {
                // A single unreadable entry (unsupported compression) should not
                // sink the whole import.
                drop(out);
                let _ = fs::remove_file(&abs);
                unsupported += 1;
                tracing::warn!("skip zip entry {}: {e}", rel.display());
                continue;
            }
        };
        if written > remaining {
            drop(out);
            let _ = fs::remove_dir_all(stage);
            return Err(format!(
                "archive expands past {} MB — import a subset instead",
                MAX_INSTALL_BYTES / (1024 * 1024)
            ));
        }
        bytes = bytes.saturating_add(written);
        files += 1;
    }

    if files == 0 {
        let _ = fs::remove_dir_all(stage);
        return Err(format!("no {kind}files in that archive"));
    }
    if symlinks > 0 {
        warnings.push(format!("skipped {symlinks} symlink(s)"));
    }
    if unsafe_paths > 0 {
        warnings.push(format!(
            "skipped {unsafe_paths} entr{} with unsafe paths",
            if unsafe_paths == 1 { "y" } else { "ies" }
        ));
    }
    if unsupported > 0 {
        warnings.push(format!(
            "skipped {unsupported} file(s) using an unsupported compression method"
        ));
    }
    Ok((files, bytes, warnings))
}

/// True when `dir` holds audio files directly (i.e. it is a bank, or a flat pack).
fn has_direct_audio(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|rd| {
        rd.flatten()
            .any(|e| e.path().is_file() && sounds::is_audio(&e.path()))
    })
}

/// Strip redundant wrapper directories, so `Pack/Pack/bd/*.wav` roots at the
/// inner `Pack` and `Pack/*.wav` roots at `Pack`.
///
/// The subtlety is knowing when to stop: a lone child directory that holds
/// audio directly is a *bank*, not a wrapper, and descending into it would
/// throw away the bank name and leave a pack of one. The exception is the very
/// first step out of the staging root, where that same shape is a flat pack
/// wrapped in a folder and descending is exactly right.
fn unwrap_single_root(dir: &Path) -> PathBuf {
    let mut cur = dir.to_path_buf();
    for depth in 0..3 {
        let Ok(rd) = fs::read_dir(&cur) else { break };
        let entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        match entries.as_slice() {
            [only] if only.is_dir() && (depth == 0 || !has_direct_audio(only)) => {
                cur = only.clone();
            }
            _ => break,
        }
    }
    cur
}

/// True when every top-level entry is a directory — the Strudel pack layout,
/// where folder names are already the bank names.
fn is_folder_shaped(root: &Path) -> bool {
    let Ok(rd) = fs::read_dir(root) else {
        return false;
    };
    let mut saw_dir = false;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            saw_dir = true;
        } else if p.is_file() && sounds::is_audio(&p) {
            return false;
        }
    }
    saw_dir
}

/// Stage a source and propose a bank mapping. Copies nothing into the library.
#[tauri::command]
pub async fn preview_pack_import(
    source: String,
    id: Option<String>,
    app_handle: AppHandle,
) -> Result<PackImportPreview, String> {
    tauri::async_runtime::spawn_blocking(move || preview_pack_import_sync(source, id, &app_handle))
        .await
        .map_err(|e| e.to_string())?
}

fn preview_pack_import_sync(
    source: String,
    id: Option<String>,
    app_handle: &AppHandle,
) -> Result<PackImportPreview, String> {
    let src = PathBuf::from(&source);
    let is_zip = src
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));

    let (token, root, staged, mut warnings, mut file_count, mut bytes) = if is_zip {
        let token = new_token();
        let dir = stage_dir(app_handle, &token)?;
        let (files, size, warns) = stage_zip(&src, &dir)?;
        (token, unwrap_single_root(&dir), true, warns, files, size)
    } else {
        if !src.is_dir() {
            return Err(format!("not a folder or .zip: {source}"));
        }
        (String::new(), src.clone(), false, Vec::new(), 0, 0)
    };

    // A folder with a pack.json is a pack already; it installs whole.
    if root.join(packs::MANIFEST).is_file() {
        let manifest = match packs::parse_manifest(&root) {
            Ok(m) => m,
            Err(e) => {
                if staged {
                    let _ = fs::remove_dir_all(stage_dir(app_handle, &token)?);
                }
                return Err(e);
            }
        };
        let viz = packs::viz_entries(&root, &manifest);
        // The install refuses an unbuilt visualizer, so the preview does too
        // rather than show a dialog for a pack that cannot go in.
        if let Some(v) = viz.iter().find(|v| !v.built) {
            if staged {
                let _ = fs::remove_dir_all(stage_dir(app_handle, &token)?);
            }
            return Err(format!(
                "visualizer pack {} is not built (no dist/index.js)",
                v.id
            ));
        }
        if !staged {
            for entry in walkdir_count(&root) {
                file_count += 1;
                bytes += entry;
            }
        }
        let over_cap = file_count > MAX_INSTALL_FILES || bytes > MAX_INSTALL_BYTES;
        if over_cap {
            warnings.push(format!(
                "over the install limit ({MAX_INSTALL_FILES} files / {} MB)",
                MAX_INSTALL_BYTES / (1024 * 1024)
            ));
        }
        let ready = ReadyPack {
            id: manifest.id.clone(),
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            authors: manifest.authors.clone(),
            license: manifest.spdx.clone(),
            description: manifest.description.clone(),
            banks: manifest.banks.iter().map(|b| b.name.clone()).collect(),
            viz,
            songs: manifest.songs.clone(),
            shows: manifest.shows.clone(),
        };
        return Ok(PackImportPreview {
            token,
            source,
            root: root.to_string_lossy().into_owned(),
            suggested_id: manifest.id,
            suggested_name: manifest.name,
            strategy: GroupStrategy::SingleBank,
            folder_shaped: false,
            file_count,
            bytes,
            over_cap,
            warnings,
            banks: Vec::new(),
            pack: Some(ready),
        });
    }

    let folder_shaped = is_folder_shaped(&root);
    let (strategy, scanned) = sounds::scan_folder_banks_detailed(&root)?;
    if scanned.is_empty() {
        if staged {
            let _ = fs::remove_dir_all(stage_dir(app_handle, &token)?);
        }
        return Err("no audio files found in that folder".into());
    }

    let label = root
        .file_name()
        .and_then(|n| n.to_str())
        .or_else(|| src.file_stem().and_then(|n| n.to_str()))
        .unwrap_or("pack");
    let suggested_id = match id {
        Some(raw) if !raw.is_empty() => raw,
        _ => packs::pack_id_from_folder_name(label),
    };

    // Names are shown post-rename: otherwise a user reads "bd", types s("bd"),
    // and silently gets the core kit instead of the pack they just imported.
    let core = packs::core_bank_names();
    let mut used: HashSet<String> = HashSet::new();
    let mut banks = Vec::with_capacity(scanned.len());
    for bank in &scanned {
        let (name, _) = packs::bank_name_for_pack(&bank.name, &suggested_id, &core, &mut used);
        let files = bank
            .files
            .iter()
            .map(|f| {
                if !staged && let Ok(meta) = fs::metadata(f) {
                    file_count += 1;
                    bytes = bytes.saturating_add(meta.len());
                }
                PreviewFile {
                    path: f.to_string_lossy().into_owned(),
                    label: display_label(
                        f.file_stem().and_then(|s| s.to_str()).unwrap_or_default(),
                    ),
                }
            })
            .collect();
        banks.push(ProposedBank {
            name,
            raw_name: bank.name.clone(),
            collides_with_core: core.contains(&bank.name),
            files,
        });
    }

    let over_cap = file_count > MAX_INSTALL_FILES || bytes > MAX_INSTALL_BYTES;
    if over_cap {
        warnings.push(format!(
            "over the import limit ({MAX_INSTALL_FILES} files / {} MB) — drop some banks below",
            MAX_INSTALL_BYTES / (1024 * 1024)
        ));
    }

    Ok(PackImportPreview {
        token,
        source,
        root: root.to_string_lossy().into_owned(),
        suggested_id,
        suggested_name: label.to_string(),
        strategy,
        folder_shaped,
        file_count,
        bytes,
        over_cap,
        warnings,
        banks,
        pack: None,
    })
}

/// Throw away a staging directory. Wired to every close path of the review UI.
#[tauri::command]
pub fn cancel_pack_import(token: String, app_handle: AppHandle) -> Result<(), String> {
    if token.is_empty() {
        return Ok(());
    }
    let dir = stage_dir(&app_handle, &token)?;
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|e| format!("remove {}: {e}", dir.display()))?;
    }
    Ok(())
}

/// Copy the reviewed mapping into `Packs/<id>/` and optionally enable it.
///
/// Everything the frontend sends is re-validated here. The review UI only
/// *proposes*; a hostile or buggy caller must not be able to talk the installer
/// into copying arbitrary files out of the user's home directory.
#[tauri::command]
pub fn commit_pack_import(
    request: CommitRequest,
    state: State<'_, AppState>,
    app_handle: AppHandle,
) -> Result<PackInstallResult, String> {
    let CommitRequest {
        token,
        source,
        root,
        id,
        name,
        banks,
        enable,
    } = request;
    if !packs::is_valid_pack_id(&id) {
        return Err(format!("invalid pack id {id:?}"));
    }
    if banks.is_empty() {
        return Err("no banks selected".into());
    }

    // The root must be the staging dir we created, or the folder the user
    // picked — never an arbitrary path handed back to us.
    let root = PathBuf::from(&root);
    if !token.is_empty() {
        let stage = stage_dir(&app_handle, &token)?;
        if !library::within(&stage, &root) {
            return Err("import root escapes its staging directory".into());
        }
    }
    if !root.is_dir() {
        return Err("import source is gone — start the import again".into());
    }

    let lib_root = state.library_root();
    packs::ensure_packs_dir(&lib_root)?;
    let packs_dir = packs::packs_root(&lib_root);
    let dest = packs_dir.join(&id);
    if dest.exists() {
        return Err(format!(
            "pack {id} already exists — remove it or pick another id"
        ));
    }

    let core = packs::core_bank_names();
    let mut used: HashSet<String> = HashSet::new();
    let mut renames: Vec<PackBankRename> = Vec::new();
    let mut manifest_banks: Vec<PackBank> = Vec::new();
    let mut bank_names: Vec<String> = Vec::new();
    let mut file_count = 0usize;
    let mut bytes = 0u64;

    // Validate the whole request before writing anything.
    let mut plan: Vec<(String, Vec<PathBuf>)> = Vec::with_capacity(banks.len());
    for bank in &banks {
        if !packs::is_valid_bank_name(&bank.name) {
            return Err(format!("bank name {:?} is not usable", bank.name));
        }
        let (final_name, rename) = packs::bank_name_for_pack(&bank.name, &id, &core, &mut used);
        if !packs::is_valid_bank_name(&final_name) {
            return Err(format!("bank name {:?} is not usable", bank.name));
        }
        if let Some(r) = rename {
            renames.push(r);
        }
        let mut files = Vec::with_capacity(bank.files.len());
        for f in &bank.files {
            let abs = PathBuf::from(f);
            if !library::within(&root, &abs) {
                return Err(format!("file escapes the import folder: {f}"));
            }
            if !abs.is_file() || !sounds::is_audio(&abs) {
                return Err(format!("not an audio file: {f}"));
            }
            let meta = fs::metadata(&abs).map_err(|e| format!("stat {f}: {e}"))?;
            file_count += 1;
            bytes = bytes.saturating_add(meta.len());
            if file_count > MAX_INSTALL_FILES {
                return Err(format!("too many files (>{MAX_INSTALL_FILES})"));
            }
            if bytes > MAX_INSTALL_BYTES {
                return Err(format!(
                    "pack would exceed {} MB",
                    MAX_INSTALL_BYTES / (1024 * 1024)
                ));
            }
            files.push(abs);
        }
        if files.is_empty() {
            continue;
        }
        plan.push((final_name, files));
    }
    if plan.is_empty() {
        return Err("every selected bank was empty".into());
    }

    fs::create_dir_all(&dest).map_err(|e| format!("create {}: {e}", dest.display()))?;

    let copy = (|| -> Result<(), String> {
        for (bank_name, files) in &plan {
            let mut rel_files = Vec::with_capacity(files.len());
            for (i, src_file) in files.iter().enumerate() {
                let ext = src_file
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("wav")
                    .to_ascii_lowercase();
                let stem = src_file
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("sample");
                let dest_name: String = format!("{i:03}_{stem}.{ext}")
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let rel = format!("banks/{bank_name}/{dest_name}");
                let dest_file = dest.join(&rel);
                if !library::within(&dest, &dest_file) {
                    return Err(format!("target file escapes pack directory: {rel}"));
                }
                packs::copy_file(src_file, &dest_file)?;
                rel_files.push(rel);
            }
            bank_names.push(bank_name.clone());
            manifest_banks.push(PackBank {
                name: bank_name.clone(),
                files: rel_files,
            });
        }
        Ok(())
    })();

    if let Err(e) = copy {
        // Never leave a half-written pack behind for the next scan to find.
        let _ = fs::remove_dir_all(&dest);
        return Err(e);
    }

    let display_name = name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| id.clone());

    let license_body = format!(
        "User-provided sample pack installed into Cycletron.\n\
         SPDX: LicenseRef-UserProvided\n\
         Source: {source}\n\
         Pack id: {id}\n"
    );
    fs::write(dest.join("LICENSE"), license_body).map_err(|e| format!("write LICENSE: {e}"))?;

    let manifest = PackManifest {
        schema: 1,
        id: id.clone(),
        name: display_name.clone(),
        version: "1.0.0".into(),
        description: format!("Imported from {source}"),
        spdx: "LicenseRef-UserProvided".into(),
        license_file: "LICENSE".into(),
        authors: vec![],
        source: Some(source.clone()),
        tags: vec!["user".into(), "imported".into()],
        banks: manifest_banks,
        viz: Vec::new(),
        songs: Vec::new(),
        shows: Vec::new(),
    };
    let json = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())? + "\n";
    fs::write(dest.join(MANIFEST), json).map_err(|e| format!("write pack.json: {e}"))?;

    let load = if enable.unwrap_or(true) {
        match packs::enable_pack_inner(&packs_dir, &id) {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!("installed {id} but could not enable it: {e}");
                None
            }
        }
    } else {
        None
    };

    if !token.is_empty() {
        let _ = fs::remove_dir_all(stage_dir(&app_handle, &token)?);
    }

    Ok(PackInstallResult {
        id,
        name: display_name,
        path: dest.to_string_lossy().into_owned(),
        banks: bank_names,
        renamed: renames,
        file_count,
        bytes,
        load,
        viz: Vec::new(),
    })
}

/// Sizes of the files under `root`, for the preview. Skips symlinks and caps depth.
fn walkdir_count(root: &Path) -> Vec<u64> {
    const MAX_DEPTH: usize = 32;
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let p = entry.path();
            if ft.is_dir() {
                stack.push((p, depth + 1));
            } else if ft.is_file()
                && let Ok(md) = entry.metadata()
            {
                out.push(md.len());
            }
        }
    }
    out
}

/// Copy a previewed pack into `Packs/<id>/` as it is, and enable it.
#[tauri::command]
pub fn commit_pack_install(
    request: InstallRequest,
    state: State<'_, AppState>,
    app_handle: AppHandle,
) -> Result<PackInstallResult, String> {
    let InstallRequest {
        token,
        root,
        enable,
        replace,
    } = request;
    let root = PathBuf::from(&root);
    if !token.is_empty() {
        let stage = stage_dir(&app_handle, &token)?;
        if !library::within(&stage, &root) {
            return Err("import root escapes its staging directory".into());
        }
    }
    if !root.is_dir() {
        return Err("import source is gone — start the import again".into());
    }
    let manifest = packs::parse_manifest(&root)?;
    let viz = packs::viz_entries(&root, &manifest);
    if let Some(v) = viz.iter().find(|v| !v.built) {
        return Err(format!(
            "visualizer pack {} is not built (no dist/index.js)",
            v.id
        ));
    }
    // A zip was capped as it was extracted; a folder is checked here.
    let sizes = walkdir_count(&root);
    let total: u64 = sizes.iter().sum();
    if sizes.len() > MAX_INSTALL_FILES || total > MAX_INSTALL_BYTES {
        return Err(format!(
            "pack is over the install limit ({MAX_INSTALL_FILES} files / {} MB)",
            MAX_INSTALL_BYTES / (1024 * 1024)
        ));
    }
    let lib_root = state.library_root();
    packs::ensure_packs_dir(&lib_root)?;
    let packs_dir = packs::packs_root(&lib_root);
    let was_enabled = packs::read_enabled(&packs_dir)
        .enabled
        .iter()
        .any(|id| id == &manifest.id);
    let (dest, file_count, bytes, existed) =
        place_pack(&root, &packs_dir, &manifest.id, replace.unwrap_or(false))?;
    let want_enabled = if existed {
        enable.unwrap_or(was_enabled)
    } else {
        enable.unwrap_or(true)
    };
    let load = if want_enabled {
        if let Some(data_dir) = state.app_data_dir() {
            packs::record_viz_trust(Some(&data_dir), &dest, &manifest)?;
        }
        match packs::enable_pack_inner(&packs_dir, &manifest.id) {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!("installed {} but could not enable it: {e}", manifest.id);
                None
            }
        }
    } else {
        None
    };
    if !token.is_empty() {
        let _ = fs::remove_dir_all(stage_dir(&app_handle, &token)?);
    }
    Ok(PackInstallResult {
        id: manifest.id.clone(),
        name: manifest.name,
        path: dest.to_string_lossy().into_owned(),
        banks: manifest.banks.iter().map(|b| b.name.clone()).collect(),
        renamed: Vec::new(),
        file_count,
        bytes,
        load,
        viz: viz.into_iter().map(|v| v.id).collect(),
    })
}

/// Copy a pack folder into `Packs/<id>` through a temp folder, so a failed
/// copy never touches what is installed. With `replace`, an installed pack of
/// the same id is swapped out. Returns the destination, files, bytes, and
/// whether a pack was there before.
fn place_pack(
    root: &Path,
    packs_dir: &Path,
    id: &str,
    replace: bool,
) -> Result<(PathBuf, usize, u64, bool), String> {
    let dest = packs_dir.join(id);
    let existed = dest.exists();
    if existed && !replace {
        return Err(format!(
            "pack {id} already exists — remove it or pick another id"
        ));
    }
    let tmp = packs_dir.join(format!(".{id}.installing"));
    let _ = fs::remove_dir_all(&tmp);
    let (files, bytes) = match packs::copy_dir_all(root, &tmp) {
        Ok(n) => n,
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            return Err(e);
        }
    };
    if existed {
        fs::remove_dir_all(&dest).map_err(|e| format!("remove {}: {e}", dest.display()))?;
    }
    fs::rename(&tmp, &dest).map_err(|e| format!("place {}: {e}", dest.display()))?;
    Ok((dest, files, bytes, existed))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "cycletron_import_{tag}_{}_{}",
            std::process::id(),
            TOKEN_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        p
    }

    /// Build a zip from (name, bytes) pairs. Names are written verbatim so a
    /// test can produce entries a well-behaved archiver never would.
    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = fs::File::create(path).unwrap();
        let mut w = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        for (name, body) in entries {
            w.start_file(*name, opts).unwrap();
            w.write_all(body).unwrap();
        }
        w.finish().unwrap();
    }

    #[test]
    fn extracts_audio_and_ignores_everything_else() {
        let dir = tmp("plain");
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("pack.zip");
        make_zip(
            &zip_path,
            &[
                ("BD-x-Kick.wav", b"RIFFfake"),
                ("SD-x-Snare.wav", b"RIFFfake"),
                ("notes.txt", b"hello"),
            ],
        );
        let stage = dir.join("stage");
        let (files, bytes, _warn) = stage_zip(&zip_path, &stage).unwrap();
        assert_eq!(files, 2, "only the audio should be extracted");
        assert!(bytes > 0);
        assert!(!stage.join("notes.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pack_archive_is_staged_whole_and_reads_as_a_ready_pack() {
        let dir = tmp("packzip");
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("christmas.zip");
        let manifest = br#"{"schema":1,"id":"christmas","name":"Christmas","version":"0.1.0",
            "authors":["x"],"license":"MIT","description":"d",
            "viz":["viz/snow"],"songs":["songs/a.strudel"],"shows":["shows/a.show.toml"]}"#;
        let viz = br#"{"id":"x/snow","name":"Snow","version":"0.1.0","author":"x","license":"MIT",
            "sdk":"^1","description":"d","modes":["snowfall"],"palettes":["evergreen"]}"#;
        make_zip(
            &zip_path,
            &[
                ("christmas/pack.json", manifest),
                ("christmas/README.md", b"a pack"),
                ("christmas/viz/snow/pack.json", viz),
                ("christmas/viz/snow/src/index.ts", b"export default 1;"),
                ("christmas/viz/snow/dist/index.js", b"export default {};"),
                ("christmas/songs/a.strudel", b"s(\"bd\")"),
                ("christmas/shows/a.show.toml", b"[show]\n"),
                ("christmas/.DS_Store", b"junk"),
            ],
        );
        let stage = dir.join("stage");
        let (files, _, warnings) = stage_zip(&zip_path, &stage).unwrap();
        assert_eq!(files, 7, "every file but the dot file is staged");
        assert!(warnings.is_empty(), "{warnings:?}");
        let root = unwrap_single_root(&stage);
        assert!(
            root.join(MANIFEST).is_file(),
            "the pack roots at its folder"
        );
        let m = packs::parse_manifest(&root).unwrap();
        assert_eq!(m.id, "christmas");
        let viz = packs::viz_entries(&root, &m);
        assert_eq!(viz.len(), 1);
        assert!(viz[0].built);
        assert_eq!(viz[0].modes, vec!["snowfall"]);
        assert!(root.join("songs/a.strudel").is_file());
        assert!(root.join("shows/a.show.toml").is_file());
        assert!(root.join("viz/snow/src/index.ts").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacing_an_installed_pack_swaps_the_folder() {
        let dir = tmp("replace");
        let packs = dir.join("Packs");
        fs::create_dir_all(&packs).unwrap();
        let v1 = dir.join("v1");
        fs::create_dir_all(&v1).unwrap();
        fs::write(v1.join("pack.json"), "1").unwrap();
        fs::write(v1.join("old.txt"), "x").unwrap();
        let v2 = dir.join("v2");
        fs::create_dir_all(&v2).unwrap();
        fs::write(v2.join("pack.json"), "2").unwrap();

        let (dest, files, _, existed) = place_pack(&v1, &packs, "demo", false).unwrap();
        assert!(!existed);
        assert_eq!(files, 2);
        assert!(
            place_pack(&v2, &packs, "demo", false).is_err(),
            "no replace, no overwrite"
        );
        assert!(dest.join("old.txt").exists());

        let (dest2, files2, _, existed2) = place_pack(&v2, &packs, "demo", true).unwrap();
        assert!(existed2);
        assert_eq!(files2, 1);
        assert_eq!(dest, dest2);
        assert!(
            !dest.join("old.txt").exists(),
            "the old folder is gone, not merged"
        );
        assert_eq!(fs::read_to_string(dest.join("pack.json")).unwrap(), "2");
        assert!(!packs.join(".demo.installing").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zip_slip_entries_never_escape_the_staging_directory() {
        let dir = tmp("slip");
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("evil.zip");
        make_zip(
            &zip_path,
            &[
                ("../../escaped.wav", b"RIFFfake"),
                ("ok/BD-x-Kick.wav", b"RIFFfake"),
            ],
        );
        let stage = dir.join("stage");
        let (files, _, _) = stage_zip(&zip_path, &stage).unwrap();
        // The traversing entry is dropped; the legitimate one survives.
        assert_eq!(files, 1);
        assert!(!dir.join("escaped.wav").exists());
        assert!(!dir.parent().unwrap().join("escaped.wav").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_archive_with_no_audio_is_refused() {
        let dir = tmp("empty");
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("docs.zip");
        make_zip(&zip_path, &[("README.md", b"nothing here")]);
        let stage = dir.join("stage");
        assert!(stage_zip(&zip_path, &stage).is_err());
        // A refused import leaves nothing behind.
        assert!(!stage.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_single_wrapper_directory_is_unwrapped() {
        let dir = tmp("nested");
        fs::create_dir_all(dir.join("Pack").join("bd")).unwrap();
        fs::write(dir.join("Pack").join("bd").join("a.wav"), b"RIFF").unwrap();
        assert_eq!(unwrap_single_root(&dir), dir.join("Pack"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The whole path a Legowelt zip takes, minus the Tauri plumbing: stage the
    /// archive, unwrap the wrapper folder, and scan it into banks. This is the
    /// case the review step exists for — before grouping, these 12 files became
    /// 12 one-sample banks.
    #[test]
    fn a_flat_hardware_pack_stages_and_scans_into_a_playable_kit() {
        let dir = tmp("e2e");
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("DX200.zip");
        let names = [
            "DX200 Pack/BD-dx200-909ishFilletKick-768kbps.wav",
            "DX200 Pack/BD-dx200-RotterdamGabberKick-768kbps.wav",
            "DX200 Pack/BD-dx200-SubBooooom-768kbps.wav",
            "DX200 Pack/SD-dx200-909Snare-768kbps.wav",
            "DX200 Pack/SD-dx200-JungleSnare-768kbps.wav",
            "DX200 Pack/HAT-dx200-909HatOPEN-768kbps.wav",
            "DX200 Pack/HAT-dx200-AnalogHatCLOSED-768kbps.wav",
            "DX200 Pack/PERC-dx200-Clave-768kbps.wav",
            "DX200 Pack/PERC-dx200-Shaker2-768kbps.wav",
            "DX200 Pack/README.txt",
        ];
        let entries: Vec<(&str, &[u8])> = names
            .iter()
            .map(|n| {
                (
                    *n,
                    if n.ends_with(".txt") {
                        &b"terms"[..]
                    } else {
                        &b"RIFFfake"[..]
                    },
                )
            })
            .collect();
        make_zip(&zip_path, &entries);

        let stage = dir.join("stage");
        let (files, _, _) = stage_zip(&zip_path, &stage).unwrap();
        assert_eq!(files, 9, "the README is not audio and is not extracted");
        assert!(!stage.join("DX200 Pack").join("README.txt").exists());

        // The single wrapper folder is stripped, so the files are loose again.
        let root = unwrap_single_root(&stage);
        assert_eq!(root, stage.join("DX200 Pack"));
        assert!(!is_folder_shaped(&root));

        let (strategy, banks) = sounds::scan_folder_banks_detailed(&root).unwrap();
        assert_eq!(strategy, GroupStrategy::LeadingTag);
        let got: Vec<(String, usize)> = banks
            .iter()
            .map(|b| (b.name.clone(), b.files.len()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("bd".to_string(), 3),
                ("hat".to_string(), 2),
                ("perc".to_string(), 2),
                ("sd".to_string(), 2),
            ]
        );

        // And the names the user would actually see, post-collision-rename.
        let core = packs::core_bank_names();
        let mut used = HashSet::new();
        let shown: Vec<String> = banks
            .iter()
            .map(|b| packs::bank_name_for_pack(&b.name, "dx200", &core, &mut used).0)
            .collect();
        assert_eq!(shown, vec!["bd_dx200", "hat", "perc_dx200", "sd_dx200"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_flat_pack_inside_one_folder_roots_at_that_folder() {
        // The Legowelt shape: PackName/BD-x-Kick.wav, no bank folders. Here the
        // lone child *does* hold audio, and descending into it is right —
        // unlike the nested case, where that shape means a bank.
        let dir = tmp("flat");
        fs::create_dir_all(dir.join("DX200 Pack")).unwrap();
        fs::write(dir.join("DX200 Pack").join("BD-x-Kick.wav"), b"RIFF").unwrap();
        fs::write(dir.join("DX200 Pack").join("SD-x-Snare.wav"), b"RIFF").unwrap();
        assert_eq!(unwrap_single_root(&dir), dir.join("DX200 Pack"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_shaped_detects_the_strudel_layout() {
        let dir = tmp("shape");
        fs::create_dir_all(dir.join("bd")).unwrap();
        fs::write(dir.join("bd").join("a.wav"), b"RIFF").unwrap();
        assert!(is_folder_shaped(&dir));
        // One loose sample at the root means the names need deriving.
        fs::write(dir.join("loose.wav"), b"RIFF").unwrap();
        assert!(!is_folder_shaped(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn display_label_trims_only_encoding_tails() {
        assert_eq!(display_label("BD-dx200-Kick-768kbps"), "BD-dx200-Kick");
        assert_eq!(display_label("Snare_16bit"), "Snare");
        // A trailing number is part of the name, not an encoding tag.
        assert_eq!(display_label("BD 01"), "BD 01");
        assert_eq!(display_label("Clap"), "Clap");
    }
}
